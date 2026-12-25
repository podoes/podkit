//! What would break, decided from what the agent reports and what the control plane knows,
//! before anything changes.

use proto::UpgradeProbe;
use serde::Serialize;
use time::OffsetDateTime;

/// Room a copy needs beyond the size of the data: the new server's WAL and catalogs.
const HEADROOM_BYTES: u64 = 512 << 20;
/// What the downtime estimate assumes is copied in a second.
const BYTES_PER_SECOND: u64 = 10 << 20;
/// Stopping, starting and comparing, whatever the size.
const FIXED_DOWNTIME_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[cfg_attr(
	feature = "openapi",
	schemars(rename = "DatabasesUpgradePreflightLevel")
)]
pub enum Level {
	Pass,
	/// Allowed once acknowledged.
	Warning,
	/// Cannot be overridden.
	Block,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Finding {
	pub title: &'static str,
	pub level: Level,
	pub detail: String,
}

/// What the control plane knows about the database, beside what its server reports.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
	pub running: bool,
	pub pitr_enabled: bool,
	pub has_backup_target: bool,
	pub last_backup: Option<OffsetDateTime>,
	pub now: OffsetDateTime,
	/// The database the backup covers.
	pub backed_up_database: &'a str,
}

fn finding(title: &'static str, level: Level, detail: impl Into<String>) -> Finding {
	Finding {
		title,
		level,
		detail: detail.into(),
	}
}

#[allow(
	clippy::cast_precision_loss,
	reason = "a size shown with one decimal of a gigabyte"
)]
fn gib(bytes: u64) -> String {
	format!("{:.1} GB", bytes as f64 / f64::from(1 << 30))
}

/// The size of the databases on the probed server.
#[must_use]
pub fn data_bytes(probe: &UpgradeProbe) -> u64 {
	probe.databases.iter().map(|d| d.bytes).sum()
}

fn disk(probe: &UpgradeProbe) -> Finding {
	const TITLE: &str = "Disk space for a second copy";
	let size = data_bytes(probe);
	let needed = size + size / 5 + HEADROOM_BYTES;
	match probe.free_bytes {
		None => finding(
			TITLE,
			Level::Warning,
			format!(
				"the free space could not be read; the copy needs about {}",
				gib(needed)
			),
		),
		Some(free) if free < needed => finding(
			TITLE,
			Level::Block,
			format!("{} free, about {} needed", gib(free), gib(needed)),
		),
		Some(free) => finding(
			TITLE,
			Level::Pass,
			format!("{} free, about {} needed", gib(free), gib(needed)),
		),
	}
}

fn extensions(probe: &UpgradeProbe) -> Finding {
	const TITLE: &str = "Extensions in the new image";
	let mut missing: Vec<String> = probe
		.databases
		.iter()
		.flat_map(|d| {
			d.extensions
				.iter()
				.filter(|e| !probe.target_extensions.contains(e))
				.map(|e| format!("{e} (database {})", d.name))
		})
		.collect();
	missing.sort_unstable();
	if missing.is_empty() {
		finding(
			TITLE,
			Level::Pass,
			"every installed extension ships with it",
		)
	} else {
		finding(
			TITLE,
			Level::Block,
			format!(
				"the new image does not ship {}: drop the extension or stay on this version",
				missing.join(", ")
			),
		)
	}
}

/// What a dump of all databases would leave behind or cannot carry. Each blocks.
fn not_carried(probe: &UpgradeProbe) -> Vec<Finding> {
	let mut found = Vec::new();
	let closed: Vec<&str> = probe
		.databases
		.iter()
		.filter(|d| !d.allow_connections)
		.map(|d| d.name.as_str())
		.collect();
	if !closed.is_empty() {
		found.push(finding(
			"Databases that take no connections",
			Level::Block,
			format!(
				"{} would not be copied: ALTER DATABASE .. ALLOW_CONNECTIONS true",
				closed.join(", ")
			),
		));
	}
	if probe.prepared_transactions > 0 {
		found.push(finding(
			"Prepared transactions",
			Level::Block,
			format!(
				"{} prepared and not committed would be lost: commit or roll them back",
				probe.prepared_transactions
			),
		));
	}
	if probe.tablespaces > 0 {
		found.push(finding(
			"Tablespaces",
			Level::Block,
			"data in a tablespace of its own is outside the database's volume",
		));
	}
	if probe.maintenance_database_settings > 0 {
		found.push(finding(
			"Settings of the postgres database",
			Level::Block,
			"a dump does not carry ALTER DATABASE .. SET on postgres or template1: reset them",
		));
	}
	found
}

/// What is carried differently or not at all, and is the owner's call.
fn left_behind(probe: &UpgradeProbe) -> Vec<Finding> {
	let mut found = Vec::new();
	if probe.replication_slots > 0 {
		found.push(finding(
			"Replication slots",
			Level::Warning,
			"they are not copied: consumers have to create them again",
		));
	}
	if probe.subscriptions > 0 {
		found.push(finding(
			"Logical replication subscriptions",
			Level::Warning,
			"they are copied disabled: enable them afterwards",
		));
	}
	if !probe.system_settings.is_empty() {
		found.push(finding(
			"Settings changed with ALTER SYSTEM",
			Level::Warning,
			format!(
				"not carried over, set them again afterwards: {}",
				probe.system_settings.join(", ")
			),
		));
	}
	found
}

fn locale(probe: &UpgradeProbe) -> Finding {
	const TITLE: &str = "Encoding and locale";
	let unusual: Vec<String> = probe
		.databases
		.iter()
		.filter(|d| {
			d.encoding != "UTF8"
				|| !["en_US.utf8", "C", "POSIX", "C.UTF-8"].contains(&d.collate.as_str())
		})
		.map(|d| format!("{} ({}, {})", d.name, d.encoding, d.collate))
		.collect();
	if unusual.is_empty() {
		finding(TITLE, Level::Pass, "UTF8 and the image's locale")
	} else {
		finding(
			TITLE,
			Level::Warning,
			format!(
				"recreated as they are; if the new image cannot, the upgrade stops and this version keeps running: {}",
				unusual.join(", ")
			),
		)
	}
}

fn backup(facts: &Facts) -> Finding {
	const TITLE: &str = "Backup";
	if !facts.has_backup_target {
		return finding(
			TITLE,
			Level::Warning,
			"no backup target, so none is taken: the old data kept on the server for 7 days is the only other copy",
		);
	}
	let last = facts.last_backup.map_or_else(
		|| "there is none yet".to_owned(),
		|at| {
			let hours = (facts.now - at).whole_hours().max(0);
			format!("the last one is {hours} h old")
		},
	);
	finding(
		TITLE,
		Level::Pass,
		format!(
			"one of the {} database is taken and restore tested first ({last}); other databases are only in the kept old data",
			facts.backed_up_database
		),
	)
}

/// How long the database will be unreachable, roughly.
#[must_use]
pub fn downtime_secs(probe: &UpgradeProbe) -> u64 {
	FIXED_DOWNTIME_SECS + data_bytes(probe) / BYTES_PER_SECOND
}

/// Every check, in the order they are shown.
#[must_use]
pub fn preflight(probe: &UpgradeProbe, facts: &Facts) -> Vec<Finding> {
	let mut findings = Vec::new();
	if !facts.running {
		findings.push(finding(
			"Database state",
			Level::Block,
			"the database must be running",
		));
	}
	findings.push(disk(probe));
	findings.push(extensions(probe));
	findings.extend(not_carried(probe));
	findings.push(locale(probe));
	findings.extend(left_behind(probe));
	findings.push(if probe.connections == 0 {
		finding("Connections", Level::Pass, "nothing is connected")
	} else {
		finding(
			"Connections",
			Level::Warning,
			format!(
				"{} open; every client loses its connection and is refused until the upgrade ends",
				probe.connections
			),
		)
	});
	if facts.pitr_enabled {
		findings.push(finding(
			"Point-in-time recovery",
			Level::Warning,
			"a new archive starts with a base backup after the upgrade; recovering to a moment before it needs the old version",
		));
	}
	findings.push(backup(facts));
	findings.push(finding(
		"Downtime",
		Level::Pass,
		format!(
			"about {} min, estimated from the size of the data",
			downtime_secs(probe).div_ceil(60)
		),
	));
	findings
}
