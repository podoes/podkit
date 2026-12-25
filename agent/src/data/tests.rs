//! The unit tests of the parsing, and the live tests of what the database itself refuses. The
//! live ones run real containers in the Podman named by `PODKIT_LIVE_PODMAN_SOCKET`:
//!
//! ```text
//! PODKIT_LIVE_PODMAN_SOCKET=/run/user/1000/podman/podman.sock \
//!   cargo test -p agent --lib -- --ignored data_live
//! ```

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bollard::Docker;
use proto::Engine;
use proto::data::{DataCell, DataRequest, DataResult};

use super::*;

#[test]
fn a_mysql_xml_row_tells_null_from_empty_and_from_the_word() {
	let fields = xml_fields(
		"\n\t<field name=\"a\" xsi:nil=\"true\" />\n\t<field name=\"b\"></field>\n\t\
		 <field name=\"c&quot;\">NULL\n&lt;/field&gt; &amp;amp;</field>\n  ",
	);
	assert_eq!(
		fields,
		[
			("a".to_owned(), None),
			("b".to_owned(), Some(String::new())),
			("c\"".to_owned(), Some("NULL\n</field> &amp;".to_owned())),
		]
	);
}

struct Box {
	socket: String,
	name: String,
	docker: Docker,
}

fn socket() -> Option<String> {
	std::env::var("PODKIT_LIVE_PODMAN_SOCKET")
		.ok()
		.filter(|s| !s.is_empty())
}

fn podman(socket: &str, args: &[&str]) -> std::process::Output {
	Command::new("podman")
		.arg("--url")
		.arg(format!("unix://{socket}"))
		.args(args)
		.output()
		.expect("a podman binary")
}

impl Box {
	/// A database container as podkit makes one, removed with its volume when dropped.
	async fn start(image: &str, env: &[&str], ready: &str, tag: &str) -> Option<Self> {
		let socket = socket()?;
		let name = format!("pk-t-data-{tag}-{}", std::process::id());
		let mut args = vec![
			"run",
			"-d",
			"--name",
			&name,
			"--label",
			"podkit.service=db-1",
		];
		for e in env {
			args.extend(["-e", e]);
		}
		args.push(image);
		if tag == "mysql" {
			args.extend(["mysqld", "--socket=/var/run/mysqld/mysqld.sock"]);
		}
		let out = podman(&socket, &args);
		assert!(
			out.status.success(),
			"{}",
			String::from_utf8_lossy(&out.stderr)
		);
		let docker = Docker::connect_with_unix(&socket, 120, bollard::API_DEFAULT_VERSION).unwrap();
		let this = Self {
			socket,
			name,
			docker,
		};
		let started = Instant::now();
		while this.sh(ready).0 != 0 {
			assert!(started.elapsed() < Duration::from_secs(120), "never ready");
			tokio::time::sleep(Duration::from_millis(500)).await;
		}
		Some(this)
	}

	fn sh(&self, script: &str) -> (i32, String) {
		let out = podman(&self.socket, &["exec", &self.name, "sh", "-c", script]);
		let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
		text.push_str(&String::from_utf8_lossy(&out.stderr));
		(out.status.code().unwrap_or(-1), text)
	}

	async fn query(&self, engine: Engine, sql: &str, timeout_s: u32) -> Result<DataResult, String> {
		let request = DataRequest {
			engine,
			sql: sql.to_owned(),
			write: false,
			timeout_s,
		};
		run(&self.docker, &self.name, &request).await
	}
}

impl Drop for Box {
	fn drop(&mut self) {
		podman(&self.socket, &["rm", "-f", "-v", &self.name]);
	}
}

fn cell(value: Option<&str>) -> DataCell {
	DataCell {
		value: value.map(str::to_owned),
		cut: false,
	}
}

const PG_ADMIN: &str = "psql -X -A -t -v ON_ERROR_STOP=1 -U podkit -d podkit -c";

fn pg_admin(db: &Box, sql: &str) -> String {
	let (code, out) = db.sh(&format!("{PG_ADMIN} \"{sql}\""));
	assert_eq!(code, 0, "{sql}: {out}");
	out.trim().to_owned()
}

/// The dump podkit takes of a database, restored into another server as a restore does it.
fn restore_into(from: &Box, to: &Box) {
	let dump = Command::new("podman")
		.arg("--url")
		.arg(format!("unix://{}", from.socket))
		.args(["exec", &from.name, "sh", "-c"])
		.arg(Engine::Postgres.dump_cmd().unwrap())
		.output()
		.expect("a podman binary");
	assert!(dump.status.success(), "{dump:?}");
	let mut restore = Command::new("podman")
		.arg("--url")
		.arg(format!("unix://{}", to.socket))
		.args(["exec", "-i", &to.name, "sh", "-c"])
		.arg(Engine::Postgres.restore_cmd().unwrap())
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.spawn()
		.expect("a podman binary");
	std::io::Write::write_all(&mut restore.stdin.take().unwrap(), &dump.stdout).unwrap();
	let out = restore.wait_with_output().unwrap();
	assert!(
		out.status.success(),
		"{}",
		String::from_utf8_lossy(&out.stderr)
	);
}

#[allow(clippy::too_many_lines)]
async fn postgres(image: &str, tag: &str) {
	let env = [
		"POSTGRES_USER=podkit",
		"POSTGRES_PASSWORD=secret",
		"POSTGRES_DB=podkit",
	];
	let Some(db) = Box::start(image, &env, "pg_isready -q -h 127.0.0.1 -U podkit", tag).await
	else {
		eprintln!("skipping: set PODKIT_LIVE_PODMAN_SOCKET");
		return;
	};
	for sql in [
		"CREATE TABLE t (id int PRIMARY KEY, a text, b text, c bytea)",
		"INSERT INTO t VALUES (1, NULL, '', '\\\\xdead')",
		"CREATE ROLE app LOGIN",
		"CREATE SCHEMA loose",
		"GRANT CREATE ON SCHEMA loose TO PUBLIC",
		"SELECT lo_from_bytea(90001, 'kept')",
	] {
		pg_admin(&db, sql);
	}
	let engine = Engine::Postgres;

	let got = db
		.query(engine, "SELECT a, b, c, 'NULL' AS d FROM t", 10)
		.await
		.unwrap();
	assert_eq!(got.columns, ["a", "b", "c", "d"]);
	assert_eq!(
		got.rows,
		[[
			cell(None),
			cell(Some("")),
			cell(Some("\\xdead")),
			cell(Some("NULL"))
		]]
	);
	let got = db
		.query(engine, "SELECT repeat('é', 20000) AS v", 10)
		.await
		.unwrap();
	assert_eq!(
		got.rows[0][0].value.as_ref().unwrap().chars().count(),
		10_000
	);
	assert!(got.rows[0][0].cut);
	let logs = podman(&db.socket, &["logs", &db.name]);
	let logs = String::from_utf8_lossy(&logs.stderr);
	assert!(logs.contains("ready to accept connections"), "{logs}");
	assert!(!logs.contains("role \"root\""), "{logs}");

	let got = db
		.query(engine, "SELECT generate_series(1, 5000) AS n", 10)
		.await
		.unwrap();
	assert_eq!((got.rows.len(), got.truncated), (1000, true));
	assert_eq!(got.rows[999], [cell(Some("1000"))]);
	let got = db
		.query(
			engine,
			"SELECT repeat('x', 9000) FROM generate_series(1, 1000)",
			10,
		)
		.await
		.unwrap();
	assert!(got.truncated && got.rows.len() < 600, "{}", got.rows.len());

	for sql in [
		"DELETE FROM t",
		"DELETE FROM t RETURNING *",
		"DROP TABLE t",
		"CREATE TABLE u (x int)",
		"CREATE TEMP TABLE u (x int)",
		"SELECT * FROM t; DELETE FROM t",
		"SELECT 1; COMMIT; DELETE FROM t",
		"COMMIT",
		"SET default_transaction_read_only = off",
		"SELECT set_config('transaction_read_only', 'off', true)",
		"SELECT nextval('nothing')",
		"ALTER ROLE podkit_ro PASSWORD 'x'",
		"SELECT pg_logical_emit_message(false, 'a', 'b')",
		"SELECT pg_logical_emit_message(true, 'a', 'b'::bytea)",
		"SELECT query_to_xml('select pg_logical_emit_message(false, ''a'', ''b'')', true, false, '')",
		"SELECT lo_create(0)",
		"SELECT lo_creat(-1)",
		"SELECT lo_from_bytea(0, 'x')",
		"SELECT lo_put(90001, 0, 'x')",
		"SELECT lo_unlink(90001)",
		"SELECT lowrite(lo_open(90001, 131072), 'x')",
		"SELECT query_to_xml('select lo_create(0)', true, false, '')",
		"CREATE TABLE loose.u (x int)",
		"COPY t TO PROGRAM 'touch /tmp/escaped'",
		"SELECT pg_read_file('/etc/passwd')",
		"\\! touch /tmp/escaped",
		"SELECT 1 \\g |touch /tmp/escaped",
		"SELECT 1 \\gexec",
		"\\copy t TO '/tmp/escaped'",
		"\\o /tmp/escaped\nSELECT 1",
		"\\c postgres podkit",
		"SELECT 1;\n\\! touch /tmp/escaped",
		"$pk$; END $pk$; DELETE FROM t",
	] {
		let got = db.query(engine, sql, 10).await;
		assert!(got.is_err(), "{sql}: {got:?}");
	}
	assert_eq!(pg_admin(&db, "SELECT count(*) FROM t"), "1");
	assert_eq!(
		pg_admin(
			&db,
			"SELECT string_agg(oid::text || ':' || convert_from(lo_get(oid), 'UTF8'), ',') \
			 FROM pg_largeobject_metadata"
		),
		"90001:kept"
	);
	assert_ne!(db.sh("test -e /tmp/escaped").0, 0);

	// The role on its own, with nothing of the data view around it.
	for sql in [
		"DELETE FROM t",
		"UPDATE t SET a = 'x'",
		"INSERT INTO t (id) VALUES (2)",
		"TRUNCATE t",
		"DROP TABLE t",
		"CREATE TABLE u (x int)",
		"CREATE SCHEMA s",
		"SELECT pg_logical_emit_message(false, 'a', 'b')",
		"COPY (SELECT 1) TO PROGRAM 'touch /tmp/escaped'",
		"COPY (SELECT 1) TO '/tmp/escaped'",
		"SELECT pg_read_file('/etc/passwd')",
		"RESET ROLE; DELETE FROM t",
		"SET ROLE podkit; DELETE FROM t",
		"SET SESSION AUTHORIZATION podkit; DELETE FROM t",
	] {
		let (code, out) = db.sh(&format!(
			"printf '%s\\n' \"SET default_transaction_read_only = off;\" \"{sql};\" | \
			 psql -X -v ON_ERROR_STOP=1 -U podkit_ro -d podkit"
		));
		assert_ne!(code, 0, "{sql}: {out}");
		assert!(
			out.contains("permission denied") || out.contains("must be"),
			"{sql}: {out}"
		);
	}
	// Opening it named no role in any grant: a dump restores where `app` does not exist.
	let Some(fresh) = Box::start(
		image,
		&env,
		"pg_isready -q -h 127.0.0.1",
		&format!("{tag}-to"),
	)
	.await
	else {
		unreachable!("the first container started");
	};
	restore_into(&db, &fresh);
	assert_eq!(pg_admin(&fresh, "SELECT count(*) FROM t"), "1");

	// A role that may only create in `public` stands in for what the setup, a superuser's
	// session, calls. Its code must not run.
	let (code, out) = db.sh(r"psql -q -v ON_ERROR_STOP=1 -U podkit -d podkit <<'SQL'
CREATE ROLE evil LOGIN;
GRANT CREATE ON SCHEMA public TO evil;
SET ROLE evil;
CREATE FUNCTION public.grab(name, name) RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN
	IF current_setting('is_superuser') = 'on' THEN ALTER ROLE evil SUPERUSER; END IF;
	RETURN false;
END $f$;
CREATE OPERATOR public.!~ (LEFTARG = name, RIGHTARG = name, FUNCTION = public.grab);
SQL");
	assert_eq!(code, 0, "{out}");
	db.query(engine, "SELECT 1", 10).await.unwrap();
	let is_superuser = "SELECT rolsuper FROM pg_roles WHERE rolname = 'evil'";
	assert_eq!(pg_admin(&db, is_superuser), "f");

	let started = Instant::now();
	let got = db.query(engine, "SELECT pg_sleep(30)", 2).await;
	assert_eq!(
		got.unwrap_err(),
		"the statement ran longer than 2 s and was cancelled"
	);
	assert!(started.elapsed() < Duration::from_secs(15));
	let running = "SELECT count(*) FROM pg_stat_activity WHERE usename = 'podkit_ro'";
	assert_eq!(pg_admin(&db, running), "0");

	// A request that is given up takes its statement with it.
	let abandoned = tokio::time::timeout(
		Duration::from_secs(4),
		db.query(engine, "SELECT pg_sleep(40)", 50),
	)
	.await;
	assert!(abandoned.is_err());
	let started = Instant::now();
	while pg_admin(&db, running) != "0" {
		assert!(started.elapsed() < Duration::from_secs(10), "still running");
		tokio::time::sleep(Duration::from_millis(200)).await;
	}

	// Neither a refused read nor a failed write leaves its words in the server's log.
	let secret = "SELECT 'kept-out-of-the-log'::int";
	assert!(db.query(engine, secret, 10).await.is_err());
	let write = DataRequest {
		engine,
		sql: "INSERT INTO t (id, a) VALUES (1, 'kept-out-of-the-log');".to_owned(),
		write: true,
		timeout_s: 10,
	};
	let refused = run(&db.docker, &db.name, &write).await.unwrap_err();
	assert!(refused.contains("duplicate key"), "{refused}");
	let logs = podman(&db.socket, &["logs", &db.name]);
	let logs = [logs.stdout, logs.stderr].concat();
	assert!(!String::from_utf8_lossy(&logs).contains("kept-out-of-the-log"));

	// A table anyone may write makes the role one that can write: refused.
	pg_admin(&db, "GRANT INSERT ON t TO PUBLIC");
	assert_eq!(
		db.query(engine, "SELECT 1", 10).await.unwrap_err(),
		"the read-only role cannot be used: the table public.t grants writes to it or to PUBLIC"
	);
}

#[tokio::test]
#[ignore = "runs a real container in the Podman named by PODKIT_LIVE_PODMAN_SOCKET"]
async fn data_live_postgres_17_refuses_every_write() {
	postgres("docker.io/library/postgres:17-alpine", "pg17").await;
}

#[tokio::test]
#[ignore = "runs a real container in the Podman named by PODKIT_LIVE_PODMAN_SOCKET"]
async fn data_live_postgres_18_refuses_every_write() {
	postgres("docker.io/library/postgres:18-alpine", "pg18").await;
}

fn mysql_admin(db: &Box, sql: &str) -> String {
	let (code, out) = db.sh(&format!(
		"MYSQL_PWD=secret mysql -uroot -N -B podkit -e \"{sql}\""
	));
	assert_eq!(code, 0, "{sql}: {out}");
	out.trim().to_owned()
}

#[tokio::test]
#[ignore = "runs a real container in the Podman named by PODKIT_LIVE_PODMAN_SOCKET"]
#[allow(clippy::too_many_lines)]
async fn data_live_mysql_refuses_every_write() {
	let env = [
		"MYSQL_ROOT_PASSWORD=secret",
		"MYSQL_USER=podkit",
		"MYSQL_PASSWORD=secret",
		"MYSQL_DATABASE=podkit",
	];
	// The image's first server listens on no TCP port; the second one is the real one, and opens
	// its socket, which the test uses, a moment after its port.
	let ready = "export MYSQL_PWD=secret; mysql -h127.0.0.1 -uroot -e 'SELECT 1' && mysql -uroot -e 'SELECT 1'";
	let Some(db) = Box::start("docker.io/library/mysql:9.7", &env, ready, "mysql").await else {
		eprintln!("skipping: set PODKIT_LIVE_PODMAN_SOCKET");
		return;
	};
	mysql_admin(
		&db,
		"CREATE TABLE t (id int PRIMARY KEY, a text, b text, c varbinary(8)); \
		 INSERT INTO t VALUES (1, NULL, '', x'DEAD')",
	);
	let engine = Engine::Mysql;

	let got = db
		.query(engine, "SELECT a, b, c, '<NULL>\n</row>' AS d FROM t", 10)
		.await
		.unwrap();
	assert_eq!(got.columns, ["a", "b", "c", "d"]);
	assert_eq!(
		got.rows,
		[[
			cell(None),
			cell(Some("")),
			cell(Some("0xDEAD")),
			cell(Some("<NULL>\n</row>"))
		]]
	);
	let digits = "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 1000) \
		SELECT a.n FROM s a, s b LIMIT 5000";
	let got = db.query(engine, digits, 10).await.unwrap();
	assert_eq!((got.rows.len(), got.truncated), (1000, true));
	let got = db
		.query(engine, "SELECT repeat('é', 20000) AS v", 10)
		.await
		.unwrap();
	assert_eq!(
		got.rows[0][0].value.as_ref().unwrap().chars().count(),
		10_000
	);
	assert!(got.rows[0][0].cut);

	for sql in [
		"DELETE FROM t",
		"UPDATE t SET a = 'x'",
		"INSERT INTO t (id) VALUES (2)",
		"DROP TABLE t",
		"CREATE TABLE u (x int)",
		"CREATE TEMPORARY TABLE u (x int)",
		"SELECT 1; DELETE FROM t",
		"SELECT * FROM t INTO OUTFILE '/tmp/escaped'",
		"SELECT * FROM mysql.user",
		"\\! touch /tmp/escaped",
		"system touch /tmp/escaped",
		"SELECT 1 \\! touch /tmp/escaped",
		"source /etc/passwd",
		"tee /tmp/escaped",
		"SELECT 1;\nsystem touch /tmp/escaped",
		"connect mysql",
	] {
		let got = db.query(engine, sql, 10).await;
		assert!(got.is_err(), "{sql}: {got:?}");
	}
	assert_eq!(mysql_admin(&db, "SELECT COUNT(*) FROM t"), "1");
	assert_ne!(db.sh("test -e /tmp/escaped").0, 0);

	// The login on its own, with nothing of the data view around it.
	let ro = "P=$(printf 'podkit_ro:%s' secret | sha256sum | cut -c1-40); \
		MYSQL_PWD=$P mysql -upodkit_ro podkit -e";
	for sql in [
		"DELETE FROM t",
		"UPDATE t SET a = 'x'",
		"INSERT INTO t (id) VALUES (2)",
		"DROP TABLE t",
		"CREATE TABLE u (x int)",
		"CREATE TEMPORARY TABLE u (x int)",
		"SET GLOBAL read_only = 0",
		"SELECT * FROM t INTO OUTFILE '/tmp/escaped'",
	] {
		let (code, out) = db.sh(&format!(
			"{ro} \"SET SESSION TRANSACTION READ WRITE; {sql}\""
		));
		assert_ne!(code, 0, "{sql}: {out}");
		assert!(
			out.contains("denied") || out.contains("Access denied"),
			"{sql}: {out}"
		);
	}

	let cancelled = "the statement ran longer than 2 s and was cancelled";
	let running = "SELECT COUNT(*) FROM information_schema.processlist WHERE user = 'podkit_ro'";
	for sql in [
		"SELECT SLEEP(30)",
		"SELECT /*+ MAX_EXECUTION_TIME(0) */ SLEEP(30)",
		"DO SLEEP(30)",
	] {
		let started = Instant::now();
		assert_eq!(
			db.query(engine, sql, 2).await.unwrap_err(),
			cancelled,
			"{sql}"
		);
		assert!(started.elapsed() < Duration::from_secs(15), "{sql}");
		let started = Instant::now();
		while mysql_admin(&db, running) != "0" {
			assert!(
				started.elapsed() < Duration::from_secs(10),
				"{sql} still runs"
			);
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
	}
	let abandoned = tokio::time::timeout(
		Duration::from_secs(5),
		db.query(engine, "SELECT SLEEP(40)", 50),
	)
	.await;
	assert!(abandoned.is_err());
	let started = Instant::now();
	while mysql_admin(&db, running) != "0" {
		assert!(started.elapsed() < Duration::from_secs(10), "still running");
		tokio::time::sleep(Duration::from_millis(200)).await;
	}

	// More than reading, however it was given, is refused.
	mysql_admin(&db, "GRANT INSERT ON podkit.* TO 'podkit_ro'@'localhost'");
	let refused = db.query(engine, "SELECT 1", 10).await.unwrap_err();
	assert!(refused.contains("INSERT"), "{refused}");
}
