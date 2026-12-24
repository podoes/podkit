//! `POST /v1/containers/{id}/data`: runs one statement of the data view inside a Postgres or
//! `MySQL` container.
//!
//! A read is held to reading by the database, three times over: it logs in as
//! [`proto::data::DATA_ROLE`], which has no right to write; it runs inside a read-only
//! transaction it cannot leave; and the server takes it as exactly one statement. Its text is
//! sent as hexadecimal, so the database client never sees it and cannot act on a client command
//! in it.

use std::fmt::Write as _;
use std::time::Duration;

use bollard::Docker;
use bollard::container::LogOutput;
use futures_util::StreamExt;
use proto::Engine;
use proto::data::{
	DATA_MAX_BYTES, DATA_MAX_CELL_CHARS, DATA_MAX_ROWS, DATA_MAX_TIMEOUT_S, DataCell, DataRequest,
	DataResult,
};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

use crate::backup::{exec_sh, exit_code};

#[cfg(test)]
mod tests;

/// Time for the client to start and to log in, on top of the statement's own.
const GRACE: Duration = Duration::from_secs(20);
/// Output read at most before the answer counts as truncated: the hexadecimal or escaped
/// spelling of [`DATA_MAX_BYTES`], with room to spare.
const MAX_OUTPUT: usize = 8 * DATA_MAX_BYTES;
const MAX_ERROR: usize = 2000;

/// Makes the role as far as it is missing, and takes from every role but the existing ones what
/// `PUBLIC` holds and would let the role write: temporary tables, `CREATE` in a schema, new large
/// objects and logical messages. Every step is skipped once done. It ends by printing whatever
/// still lets the role write.
const POSTGRES_SETUP: &str = r"SET client_min_messages = warning;
DO $pk$
DECLARE
	others text;
	item record;
BEGIN
	PERFORM pg_advisory_xact_lock(hashtext('podkit_ro'));
	IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'podkit_ro') THEN
		CREATE ROLE podkit_ro LOGIN;
	END IF;
	IF EXISTS (SELECT 1 FROM pg_authid WHERE rolname = 'podkit_ro' AND (NOT rolcanlogin OR rolsuper
		OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls OR NOT rolinherit
		OR rolpassword IS NOT NULL)) THEN
		ALTER ROLE podkit_ro WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION
			NOBYPASSRLS INHERIT PASSWORD NULL;
	END IF;
	IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'podkit_ro'
		AND ARRAY['default_transaction_read_only=on', 'log_statement=none',
			'log_min_duration_statement=-1', 'log_min_error_statement=panic',
			'log_min_messages=panic'] <@ rolconfig) THEN
		ALTER ROLE podkit_ro SET default_transaction_read_only = on;
		-- What is read, and the statement that read it, stay out of the server's log.
		ALTER ROLE podkit_ro SET log_statement = 'none';
		ALTER ROLE podkit_ro SET log_min_duration_statement = -1;
		ALTER ROLE podkit_ro SET log_min_error_statement = 'panic';
		ALTER ROLE podkit_ro SET log_min_messages = 'panic';
	END IF;
	IF NOT pg_has_role('podkit_ro', 'pg_read_all_data', 'MEMBER') THEN
		GRANT pg_read_all_data TO podkit_ro;
	END IF;
	SELECT string_agg(quote_ident(rolname), ', ') INTO others FROM pg_roles
		-- podkit's own logins need none of it, and a dump that named them would not restore.
		WHERE rolname NOT IN ('podkit_ro', 'podkit_pooler') AND rolname !~ '^pg_' AND NOT rolsuper;
	IF EXISTS (SELECT 1 FROM pg_database d,
		aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a
		WHERE d.datname = current_database() AND a.grantee = 0 AND a.privilege_type = 'TEMPORARY') THEN
		IF others IS NOT NULL THEN
			EXECUTE format('GRANT TEMPORARY ON DATABASE %I TO %s', current_database(), others);
		END IF;
		EXECUTE format('REVOKE TEMPORARY ON DATABASE %I FROM PUBLIC', current_database());
	END IF;
	FOR item IN SELECT n.nspname FROM pg_namespace n
		WHERE n.nspname !~ '^pg_(temp|toast)' AND EXISTS (
			SELECT 1 FROM aclexplode(coalesce(n.nspacl, acldefault('n', n.nspowner))) a
			WHERE a.grantee = 0 AND a.privilege_type = 'CREATE') LOOP
		IF others IS NOT NULL THEN
			EXECUTE format('GRANT CREATE ON SCHEMA %I TO %s', item.nspname, others);
		END IF;
		EXECUTE format('REVOKE CREATE ON SCHEMA %I FROM PUBLIC', item.nspname);
	END LOOP;
	FOR item IN SELECT p.oid::regprocedure AS signature FROM pg_proc p
		WHERE p.pronamespace = 'pg_catalog'::regnamespace AND p.proname IN ('lo_creat', 'lo_create',
			'lo_from_bytea', 'lo_put', 'lowrite', 'lo_unlink', 'lo_truncate', 'lo_truncate64',
			'pg_logical_emit_message') AND EXISTS (
			SELECT 1 FROM aclexplode(coalesce(p.proacl, acldefault('f', p.proowner))) a
			WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE') LOOP
		IF others IS NOT NULL THEN
			EXECUTE format('GRANT EXECUTE ON FUNCTION %s TO %s', item.signature, others);
		END IF;
		EXECUTE format('REVOKE EXECUTE ON FUNCTION %s FROM PUBLIC', item.signature);
	END LOOP;
END $pk$;
SELECT format('the table %I.%I grants writes to it or to PUBLIC', n.nspname, c.relname)
	FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
	WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname !~ '^pg_'
		AND n.nspname <> 'information_schema'
		AND (has_table_privilege('podkit_ro', c.oid, 'INSERT, UPDATE, DELETE, TRUNCATE')
			OR has_any_column_privilege('podkit_ro', c.oid, 'INSERT, UPDATE'))
UNION ALL
SELECT format('it is a member of %I', g.rolname) FROM pg_auth_members m
	JOIN pg_roles g ON g.oid = m.roleid JOIN pg_roles r ON r.oid = m.member
	WHERE r.rolname = 'podkit_ro' AND g.rolname <> 'pg_read_all_data'
LIMIT 1;
\q
";

/// Waits for the server to listen on TCP (the image's first start listens on the socket only).
const WAIT: &str = "for i in $(seq 1 30); do pg_isready -q -h 127.0.0.1 && break; sleep 1; done; ";

fn postgres_sh(user: &str, flags: &str) -> String {
	format!(
		"exec psql -X -q -w -v ON_ERROR_STOP=1 -v SHOW_CONTEXT=never -v VERBOSITY=terse {flags} \
		 -U {user} -d \"$POSTGRES_DB\""
	)
}

/// The `mysql` role's password: derived from the root password, so nothing is stored, and only
/// a login from inside the container can use it.
const MYSQL_PASSWORD: &str =
	"P=$(printf 'podkit_ro:%s' \"$MYSQL_ROOT_PASSWORD\" | sha256sum | cut -c1-40); ";

const MYSQL_SETUP: &str = r#"grants() { MYSQL_PWD="$P" mysql -upodkit_ro -N -B -e 'SHOW GRANTS'; }
if ! grants 2>/dev/null | grep -q '^GRANT SELECT ON '; then
	D=$(printf '%s' "$MYSQL_DATABASE" | sed 's/[_%]/\\&/g; s/`/``/g')
	MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot -e "CREATE USER IF NOT EXISTS 'podkit_ro'@'localhost' IDENTIFIED BY '$P'; ALTER USER 'podkit_ro'@'localhost' IDENTIFIED BY '$P'; GRANT SELECT ON \`$D\`.* TO 'podkit_ro'@'localhost'" || exit 1
fi
grants"#;

const MYSQL_READ: &str = "MYSQL_PWD=\"$P\" exec mysql -upodkit_ro --binary-mode --xml --quick \
	--unbuffered --binary-as-hex --max-allowed-packet=64M --default-character-set=utf8mb4 \
	\"$MYSQL_DATABASE\"";

const MYSQL_WRITE: &str = "MYSQL_PWD=\"$MYSQL_PASSWORD\" exec mysql -u\"$MYSQL_USER\" \
	--binary-mode --unbuffered -N -B --default-character-set=utf8mb4 \"$MYSQL_DATABASE\"";

fn hex(text: &str) -> String {
	let mut out = String::with_capacity(text.len() * 2);
	for byte in text.bytes() {
		let _ = write!(out, "{byte:02x}");
	}
	out
}

fn unhex(text: &str) -> Option<String> {
	let bytes = text.as_bytes();
	if !bytes.len().is_multiple_of(2) {
		return None;
	}
	let bytes = bytes
		.as_chunks::<2>()
		.0
		.iter()
		.map(|pair| {
			let pair = std::str::from_utf8(pair).ok()?;
			u8::from_str_radix(pair, 16).ok()
		})
		.collect::<Option<Vec<u8>>>()?;
	String::from_utf8(bytes).ok()
}

/// The script of one read. `sql` is data to the client: only the server decodes it.
fn postgres_read(sql: &str, timeout_ms: u32) -> String {
	format!(
		r"\set QUIET 1
SET client_min_messages = notice;
SET statement_timeout = {timeout_ms};
BEGIN READ ONLY;
DO $pk$
DECLARE
	item record;
	line pg_catalog.text;
	seen int := 0;
	size bigint := 0;
BEGIN
	RAISE NOTICE 'pk:p %', pg_catalog.pg_backend_pid();
	FOR item IN EXECUTE pg_catalog.convert_from(pg_catalog.decode('{}', 'hex'), 'UTF8') LOOP
		seen := seen OPERATOR(pg_catalog.+) 1;
		IF seen OPERATOR(pg_catalog.>) {DATA_MAX_ROWS} THEN
			RAISE NOTICE 'pk:t';
			EXIT;
		END IF;
		SELECT pg_catalog.json_agg(pg_catalog.json_build_array(key,
			pg_catalog.left(value, {DATA_MAX_CELL_CHARS}),
			pg_catalog.length(value) OPERATOR(pg_catalog.>) {DATA_MAX_CELL_CHARS}))::pg_catalog.text
			INTO line FROM pg_catalog.json_each_text(pg_catalog.row_to_json(item));
		size := size OPERATOR(pg_catalog.+) coalesce(pg_catalog.octet_length(line), 0);
		IF size OPERATOR(pg_catalog.>) {DATA_MAX_BYTES} THEN
			RAISE NOTICE 'pk:t';
			EXIT;
		END IF;
		RAISE NOTICE 'pk:r %', pg_catalog.encode(
			pg_catalog.convert_to(coalesce(line, '[]'), 'UTF8'), 'hex');
	END LOOP;
END $pk$;
ROLLBACK;
\q
",
		hex(sql)
	)
}

fn mysql_read(sql: &str, timeout_ms: u32) -> String {
	format!(
		"SET SESSION max_execution_time = {timeout_ms};
SET SESSION sql_select_limit = {};
SET SESSION TRANSACTION READ ONLY;
SELECT CONNECTION_ID() AS pk_connection;
SET @pk = CONVERT(X'{}' USING utf8mb4);
PREPARE pk FROM @pk;
EXECUTE pk;
",
		DATA_MAX_ROWS + 1,
		hex(sql)
	)
}

/// What a `psql` notice line says for the answer.
fn postgres_line(line: &str, result: &mut DataResult) -> Option<u32> {
	let (_, message) = line.split_once("NOTICE:  pk:")?;
	match message.split_once(' ').unwrap_or((message, "")) {
		("p", pid) => return pid.parse().ok(),
		("t", _) => result.truncated = true,
		("r", data) => {
			let cells: Vec<(String, Option<String>, Option<bool>)> = unhex(data)
				.and_then(|json| serde_json::from_str(&json).ok())
				.unwrap_or_default();
			if result.rows.is_empty() {
				result.columns = cells.iter().map(|c| c.0.clone()).collect();
			}
			result.rows.push(
				cells
					.into_iter()
					.map(|(_, value, cut)| DataCell {
						value,
						cut: cut == Some(true),
					})
					.collect(),
			);
		}
		_ => {}
	}
	None
}

fn unescape(text: &str) -> String {
	if !text.contains('&') {
		return text.to_owned();
	}
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some((before, after)) = rest.split_once('&') {
		out.push_str(before);
		let entity = [
			("lt;", '<'),
			("gt;", '>'),
			("amp;", '&'),
			("quot;", '"'),
			("apos;", '\''),
			("#0;", '\0'),
		]
		.into_iter()
		.find_map(|(name, c)| Some((after.strip_prefix(name)?, c)));
		if let Some((after, c)) = entity {
			out.push(c);
			rest = after;
		} else {
			out.push('&');
			rest = after;
		}
	}
	out.push_str(rest);
	out
}

/// The `(name, value)` of every `<field>` of one `<row>` of `mysql --xml`.
fn xml_fields(row: &str) -> Vec<(String, Option<String>)> {
	let mut fields = Vec::new();
	let mut rest = row;
	// Values and names have their `<`, `>` and `"` escaped, so these only match markup.
	while let Some((_, tag)) = rest.split_once("<field name=\"") {
		let Some((name, tag)) = tag.split_once('"') else {
			break;
		};
		let Some((attributes, body)) = tag.split_once('>') else {
			break;
		};
		if attributes.ends_with('/') {
			let null = attributes.contains("xsi:nil=\"true\"");
			fields.push((unescape(name), (!null).then(String::new)));
			rest = body;
			continue;
		}
		let Some((value, after)) = body.split_once("</field>") else {
			break;
		};
		fields.push((unescape(name), Some(unescape(value))));
		rest = after;
	}
	fields
}

/// Takes one row into the answer; `false` once the answer is full.
fn mysql_row(
	fields: Vec<(String, Option<String>)>,
	size: &mut usize,
	result: &mut DataResult,
) -> bool {
	if result.rows.is_empty() {
		result.columns = fields.iter().map(|f| f.0.clone()).collect();
	}
	let row: Vec<DataCell> = fields
		.into_iter()
		.map(|(name, value)| {
			let mut cut = false;
			let value = value.map(|mut v| {
				if let Some((at, _)) = v.char_indices().nth(DATA_MAX_CELL_CHARS) {
					v.truncate(at);
					cut = true;
				}
				v
			});
			*size += name.len() + value.as_ref().map_or(0, String::len);
			DataCell { value, cut }
		})
		.collect();
	if result.rows.len() == DATA_MAX_ROWS || *size > DATA_MAX_BYTES {
		result.truncated = true;
		return false;
	}
	result.rows.push(row);
	true
}

async fn kill(docker: Docker, container: String, script: String) {
	let run = async {
		let mut exec = exec_sh(&docker, &container, script, false).await?;
		while exec.output.next().await.is_some() {}
		Ok::<_, String>(())
	};
	if !matches!(tokio::time::timeout(GRACE, run).await, Ok(Ok(()))) {
		tracing::warn!(container, "could not end an abandoned data view query");
	}
}

/// Ends the statement in the server when dropped while armed: a request that is given up, or one
/// that ran out of time or room, must not leave its query running.
struct Running {
	docker: Docker,
	container: String,
	kill: Option<String>,
}

impl Drop for Running {
	fn drop(&mut self) {
		if let Some(script) = self.kill.take() {
			tokio::spawn(kill(self.docker.clone(), self.container.clone(), script));
		}
	}
}

struct Output {
	code: i64,
	stdout: String,
	stderr: String,
}

/// Runs `script` in the container with `input` on stdin and collects what it prints.
async fn run_all(
	docker: &Docker,
	container: &str,
	script: String,
	input: &str,
) -> Result<Output, String> {
	let mut exec = exec_sh(docker, container, script, true).await?;
	send(&mut exec.input, input).await?;
	let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
	while let Some(item) = exec.output.next().await {
		match item.map_err(|e| format!("exec stream: {e}"))? {
			LogOutput::StdErr { message } => stderr.extend_from_slice(&message),
			other => stdout.extend_from_slice(&other.into_bytes()),
		}
		if stdout.len() + stderr.len() > MAX_OUTPUT {
			return Err("the database printed too much".to_owned());
		}
	}
	Ok(Output {
		code: exit_code(docker, &exec.id).await?,
		stdout: String::from_utf8_lossy(&stdout).into_owned(),
		stderr: String::from_utf8_lossy(&stderr).into_owned(),
	})
}

async fn send(input: &mut (impl tokio::io::AsyncWrite + Unpin), text: &str) -> Result<(), String> {
	let failed = |e| format!("cannot write to the database client: {e}");
	input.write_all(text.as_bytes()).await.map_err(failed)?;
	input.shutdown().await.map_err(failed)
}

/// The database's own words for what went wrong.
fn reason(stderr: &str) -> String {
	let line = stderr
		.lines()
		.find_map(|l| {
			["ERROR:", "FATAL:", "ERROR "]
				.iter()
				.find_map(|mark| l.find(mark).map(|at| &l[at..]))
		})
		.unwrap_or("the database client failed");
	line.chars().take(MAX_ERROR).collect()
}

fn timed_out(seconds: u32) -> String {
	format!("the statement ran longer than {seconds} s and was cancelled")
}

async fn prepare_role(docker: &Docker, container: &str, engine: Engine) -> Result<(), String> {
	let failed = |what: &str| format!("the read-only role cannot be used: {what}");
	let (script, input) = match engine {
		Engine::Postgres => (
			format!("{WAIT}{}", postgres_sh("\"$POSTGRES_USER\"", "-A -t")),
			POSTGRES_SETUP,
		),
		_ => (format!("{MYSQL_PASSWORD}{MYSQL_SETUP}"), ""),
	};
	let out = run_all(docker, container, script, input).await?;
	if out.code != 0 {
		return Err(failed(&reason(&out.stderr)));
	}
	let extra = match engine {
		Engine::Postgres => out.stdout.lines().find(|l| !l.trim().is_empty()),
		// Anything beyond reading tables is more than a read-only login may hold.
		_ => out.stdout.lines().find(|l| {
			!(l.starts_with("GRANT USAGE ON *.* ") || l.starts_with("GRANT SELECT ON `"))
				|| l.contains("WITH GRANT OPTION")
		}),
	};
	extra.map_or(Ok(()), |what| Err(failed(what)))
}

/// A read while its output arrives.
struct Reading {
	postgres: bool,
	limit: Duration,
	result: DataResult,
	size: usize,
	running: Running,
	/// Since the statement was handed to the server.
	started: Option<Instant>,
	deadline: Instant,
	/// psql says everything on stderr; mysql the rows on stdout and errors on stderr.
	errors: Vec<u8>,
}

impl Reading {
	/// Takes one line of psql, or one `<row>` of mysql; `false` once the answer is full.
	fn take(&mut self, chunk: &str) -> Result<bool, String> {
		if self.postgres {
			if let Some(pid) = postgres_line(chunk, &mut self.result) {
				// Only the first such notice is the script's own.
				if self.running.kill.is_none() {
					self.started(format!(
						"PGOPTIONS='-c search_path=pg_catalog,pg_temp' exec psql -X -q -w \
						 -U \"$POSTGRES_USER\" -d postgres -c \"SELECT \
						 pg_terminate_backend(pid) FROM pg_stat_activity WHERE pid = {pid} AND \
						 usename = 'podkit_ro'\""
					));
				}
			} else if chunk.contains("ERROR:") || chunk.contains("FATAL:") {
				self.errors.extend_from_slice(chunk.as_bytes());
				self.errors.push(b'\n');
			}
			return Ok(true);
		}
		let Some((_, row)) = chunk.split_once("<row>") else {
			return Ok(true);
		};
		let fields = xml_fields(row);
		if self.running.kill.is_some() {
			return Ok(mysql_row(fields, &mut self.size, &mut self.result));
		}
		let id = fields
			.first()
			.and_then(|f| f.1.as_deref())
			.and_then(|v| v.parse::<u64>().ok())
			.ok_or_else(|| "the database did not name the connection".to_owned())?;
		self.started(format!(
			"MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" exec mysql -uroot -e 'KILL {id}'"
		));
		self.deadline = Instant::now() + self.limit;
		Ok(true)
	}

	fn started(&mut self, kill: String) {
		self.running.kill = Some(kill);
		self.started = Some(Instant::now());
	}
}

async fn read(
	docker: &Docker,
	container: &str,
	request: &DataRequest,
) -> Result<DataResult, String> {
	let seconds = request.timeout_s.clamp(1, DATA_MAX_TIMEOUT_S);
	let limit = Duration::from_secs(u64::from(seconds));
	tokio::time::timeout(GRACE, prepare_role(docker, container, request.engine))
		.await
		.map_err(|_| "the database did not answer".to_owned())??;

	let postgres = request.engine == Engine::Postgres;
	let (script, input) = if postgres {
		(
			postgres_sh("podkit_ro", ""),
			postgres_read(&request.sql, seconds * 1000),
		)
	} else {
		(
			format!("{MYSQL_PASSWORD}{MYSQL_READ}"),
			mysql_read(&request.sql, seconds * 1000),
		)
	};
	let mut exec = exec_sh(docker, container, script, true).await?;
	send(&mut exec.input, &input).await?;

	let mut reading = Reading {
		postgres,
		limit,
		result: DataResult::default(),
		size: 0,
		running: Running {
			docker: docker.clone(),
			container: container.to_owned(),
			kill: None,
		},
		started: None,
		deadline: Instant::now() + limit + GRACE,
		errors: Vec::new(),
	};
	// Each complete line of psql, or `<row>` of mysql, is taken as soon as it is here.
	let end: &[u8] = if postgres { b"\n" } else { b"</row>" };
	let mut pending = Vec::new();
	let mut received = 0;
	// An early return leaves `running` armed, so the statement is ended.
	loop {
		let Ok(item) = tokio::time::timeout_at(reading.deadline, exec.output.next()).await else {
			return Err(timed_out(seconds));
		};
		let Some(item) = item else { break };
		match item.map_err(|e| format!("exec stream: {e}"))? {
			LogOutput::StdErr { message } if !postgres => {
				reading.errors.extend_from_slice(&message);
			}
			other => pending.extend_from_slice(&other.into_bytes()),
		}
		let mut taken = 0;
		while let Some(at) = pending[taken..].windows(end.len()).position(|w| w == end) {
			let chunk = String::from_utf8_lossy(&pending[taken..taken + at]);
			if !reading.take(&chunk)? {
				return Ok(reading.result);
			}
			taken += at + end.len();
			received += at;
		}
		pending.drain(..taken);
		if received + pending.len() + reading.errors.len() > MAX_OUTPUT {
			reading.result.truncated = true;
			return Ok(reading.result);
		}
	}
	let code = exit_code(docker, &exec.id).await?;
	// The server is done with the statement.
	reading.running.kill = None;
	let errors = String::from_utf8_lossy(&reading.errors);
	// `SLEEP` cut off by max_execution_time answers as if nothing had happened.
	if errors.contains("statement timeout")
		|| errors.contains("maximum statement execution time")
		|| reading.started.is_some_and(|s| s.elapsed() >= limit)
	{
		return Err(timed_out(seconds));
	}
	if code != 0 {
		return Err(reason(&errors));
	}
	Ok(reading.result)
}

async fn write(
	docker: &Docker,
	container: &str,
	request: &DataRequest,
) -> Result<DataResult, String> {
	let seconds = request.timeout_s.clamp(1, DATA_MAX_TIMEOUT_S);
	let limit = Duration::from_secs(u64::from(seconds));
	let (script, input) = if request.engine == Engine::Postgres {
		(
			format!("{WAIT}{}", postgres_sh("\"$POSTGRES_USER\"", "")),
			format!(
				// The statement holds row values: it stays out of the server's log.
				"\\set QUIET 1\nSET log_statement = 'none';\nSET log_min_duration_statement = -1;\n\
				 SET log_min_error_statement = 'panic';\nSET log_min_messages = 'panic';\n\
				 SET statement_timeout = {};\n{}\n\\q\n",
				seconds * 1000,
				request.sql
			),
		)
	} else {
		(
			MYSQL_WRITE.to_owned(),
			format!(
				"SET SESSION innodb_lock_wait_timeout = {seconds};\n\
				 SET SESSION max_execution_time = {};\n{}\n",
				seconds * 1000,
				request.sql
			),
		)
	};
	let out = tokio::time::timeout(limit + GRACE, run_all(docker, container, script, &input))
		.await
		.map_err(|_| timed_out(seconds))??;
	if out.code != 0 {
		return Err(reason(&out.stderr));
	}
	let matched = out
		.stdout
		.lines()
		.rev()
		.find_map(|l| l.trim().strip_prefix("pk:n ")?.parse().ok())
		.ok_or_else(|| "the database gave no answer".to_owned())?;
	Ok(DataResult {
		matched: Some(matched),
		..DataResult::default()
	})
}

/// Runs `request` inside `container`.
///
/// # Errors
/// The database's own message, for the person who sent the statement. It may quote row data, so
/// it is never logged.
pub async fn run(
	docker: &Docker,
	container: &str,
	request: &DataRequest,
) -> Result<DataResult, String> {
	if !matches!(request.engine, Engine::Postgres | Engine::Mysql) {
		return Err("only Postgres and MySQL have a data view".to_owned());
	}
	if request.write {
		write(docker, container, request).await
	} else {
		read(docker, container, request).await
	}
}
