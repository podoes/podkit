//! The names and labels podkit gives what it makes on a host. A changed name loses track of
//! what already runs under the old one, so the test below spells each out.

/// Every container name podkit gives starts with this.
pub const PREFIX: &str = "podkit-";
/// Marks a container with the service it runs.
pub const SERVICE_LABEL: &str = "podkit.service";

/// The containers a build starts.
pub const BUILD_PREFIX: &str = "podkit-build-";
/// Restore drill containers.
pub const DRILL_PREFIX: &str = "podkit-drill-";
/// Image scan containers.
pub const SCAN_PREFIX: &str = "podkit-scan-";
/// Database upgrade containers.
pub const UPGRADE_PREFIX: &str = "podkit-upgrade-";

/// What a service is known as as a whole: podgate's app and Traefik's service name.
#[must_use]
pub fn service(service: &str) -> String {
	format!("{PREFIX}{service}")
}

/// What the name of every container of `service` starts with.
#[must_use]
pub fn replica_prefix(service: &str) -> String {
	format!("{PREFIX}{service}-")
}

/// The container name of replica `index` (0-based). The first keeps the name a single
/// container always had, so a service scaled down to one is not renamed.
#[must_use]
pub fn replica(service: &str, instance_id: i64, index: usize) -> String {
	numbered(format!("{PREFIX}{service}-{instance_id}"), index)
}

/// The name of canary replica `index` (0-based).
#[must_use]
pub fn canary(service: &str, instance_id: i64, index: usize) -> String {
	numbered(format!("{PREFIX}{service}-canary-{instance_id}"), index)
}

fn numbered(first: String, index: usize) -> String {
	if index == 0 {
		first
	} else {
		format!("{first}-r{}", index + 1)
	}
}

/// What every image tag built for `service` starts with.
#[must_use]
pub fn image_prefix(service: &str) -> String {
	format!("{PREFIX}{service}:")
}

/// Whether `tag` is an image built for `service`. Podman lists a tag under its full name.
#[must_use]
pub fn is_image_of(tag: &str, service: &str) -> bool {
	["docker.io/library/", "localhost/"]
		.iter()
		.find_map(|registry| tag.strip_prefix(registry))
		.unwrap_or(tag)
		.starts_with(&image_prefix(service))
}

/// A container that does one job and is removed. `pid` and `seq` keep concurrent jobs apart.
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs, reason = "each variant is named after its job")]
pub enum Helper<'a> {
	BucketIo { pid: u32, seq: u64 },
	Chat { pid: u32, seq: u64 },
	Cron(i64),
	Drill(i64),
	Mcp { pid: u32, seq: u64 },
	ModelDownload(&'a str),
	Pitr(u64),
	Predeploy(&'a str),
	Probe { pid: u32, seq: u64 },
	RuntimeProbe(&'a str),
	UpgradeSource(i64),
	UpgradeTarget(i64),
	UpgradeProbe(u64),
	VolumeBackup(i64),
	VolumeRestore(u64),
}

impl Helper<'_> {
	/// The container name.
	#[must_use]
	pub fn name(self) -> String {
		match self {
			Self::BucketIo { pid, seq } => format!("podkit-bucket-io-{pid}-{seq}"),
			Self::Chat { pid, seq } => format!("podkit-chat-{pid}-{seq}"),
			Self::Cron(run) => format!("podkit-cron-{run}"),
			Self::Drill(drill) => format!("{DRILL_PREFIX}{drill}"),
			Self::Mcp { pid, seq } => format!("podkit-mcp-{pid}-{seq}"),
			Self::ModelDownload(volume) => format!("podkit-modeldl-{volume}"),
			Self::Pitr(seq) => format!("podkit-pitr-{seq}"),
			Self::Predeploy(service) => format!("podkit-predeploy-{service}"),
			Self::Probe { pid, seq } => format!("podkit-probe-{pid}-{seq}"),
			Self::RuntimeProbe(class) => format!("podkit-runtime-probe-{class}"),
			Self::UpgradeSource(database) => format!("{UPGRADE_PREFIX}src-{database}"),
			Self::UpgradeTarget(database) => format!("{UPGRADE_PREFIX}dst-{database}"),
			Self::UpgradeProbe(seq) => format!("{UPGRADE_PREFIX}probe-{seq}"),
			Self::VolumeBackup(backup) => format!("podkit-volbk-{backup}"),
			Self::VolumeRestore(seq) => format!("podkit-volrs-{seq}"),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_are_what_running_hosts_already_have() {
		let table = [
			(service("app-7"), "podkit-app-7"),
			(replica_prefix("app-7"), "podkit-app-7-"),
			(replica("app-7", 12, 0), "podkit-app-7-12"),
			(replica("app-7", 12, 2), "podkit-app-7-12-r3"),
			(canary("app-7", 12, 0), "podkit-app-7-canary-12"),
			(canary("app-7", 12, 1), "podkit-app-7-canary-12-r2"),
			(image_prefix("app-7"), "podkit-app-7:"),
			(
				Helper::BucketIo { pid: 5, seq: 6 }.name(),
				"podkit-bucket-io-5-6",
			),
			(Helper::Chat { pid: 5, seq: 6 }.name(), "podkit-chat-5-6"),
			(Helper::Cron(3).name(), "podkit-cron-3"),
			(Helper::Drill(3).name(), "podkit-drill-3"),
			(Helper::Mcp { pid: 5, seq: 6 }.name(), "podkit-mcp-5-6"),
			(Helper::ModelDownload("m").name(), "podkit-modeldl-m"),
			(Helper::Pitr(3).name(), "podkit-pitr-3"),
			(Helper::Predeploy("app-7").name(), "podkit-predeploy-app-7"),
			(Helper::Probe { pid: 5, seq: 6 }.name(), "podkit-probe-5-6"),
			(
				Helper::RuntimeProbe("runsc").name(),
				"podkit-runtime-probe-runsc",
			),
			(Helper::UpgradeSource(3).name(), "podkit-upgrade-src-3"),
			(Helper::UpgradeTarget(3).name(), "podkit-upgrade-dst-3"),
			(Helper::UpgradeProbe(3).name(), "podkit-upgrade-probe-3"),
			(Helper::VolumeBackup(3).name(), "podkit-volbk-3"),
			(Helper::VolumeRestore(3).name(), "podkit-volrs-3"),
		];
		for (made, expected) in table {
			assert_eq!(made, expected);
		}
		assert_eq!(PREFIX, "podkit-");
		assert_eq!(SERVICE_LABEL, "podkit.service");
		assert_eq!(BUILD_PREFIX, "podkit-build-");
		assert_eq!(SCAN_PREFIX, "podkit-scan-");
	}
}
