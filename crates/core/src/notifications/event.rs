//! The events podkit can tell people about, in one place: what they are called, how serious
//! they are by default and which ones come in up/down pairs.

use serde::{Deserialize, Serialize};

use crate::ids::{EnvironmentId, ProjectId, TeamId};

/// How serious an event is. A rule's minimum severity filters on it, and quiet hours let
/// only [`Severity::Critical`] through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Severity {
	Info,
	Warning,
	Critical,
}

impl Severity {
	pub const ALL: [Self; 3] = [Self::Info, Self::Warning, Self::Critical];

	pub fn as_str(self) -> &'static str {
		match self {
			Self::Info => "info",
			Self::Warning => "warning",
			Self::Critical => "critical",
		}
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::Info => "Info",
			Self::Warning => "Warning",
			Self::Critical => "Critical",
		}
	}

	pub fn parse(s: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|v| v.as_str() == s)
	}

	/// The stored form, `0` to `2`.
	pub fn rank(self) -> i16 {
		match self {
			Self::Info => 0,
			Self::Warning => 1,
			Self::Critical => 2,
		}
	}

	pub fn from_rank(rank: i16) -> Self {
		match rank {
			..=0 => Self::Info,
			1 => Self::Warning,
			_ => Self::Critical,
		}
	}
}

/// What happened. Adding a kind here is all it takes for rules to offer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
	DeploySucceeded,
	DeployFailed,
	Rollback,
	ServerUnreachable,
	ServerRecovered,
	/// Most of a team's servers stopped answering at once, so none was marked down: the fault
	/// may be podkit's own network.
	ServerHealthHeld,
	/// A server was marked down: what is moved off it and what stays.
	ServerDown,
	/// Failover could not move an application off a down server, or its move failed.
	FailoverFailed,
	BackupFailed,
	BackupSucceeded,
	/// A scheduled task failed on its last attempt.
	CronFailed,
	/// A scheduled task that was failing ran well again.
	CronRecovered,
	/// A new critical or "act now" finding.
	Vulnerability,
	DiskHigh,
	CertExpiring,
	ContainerOom,
	CrashLoop,
	ModelCrashed,
	/// Wired by the uptime card.
	UptimeDown,
	/// Wired by the uptime card.
	UptimeUp,
	/// A metric alert fired.
	MetricAlert,
	/// A metric alert's value is back under its threshold.
	MetricRecovered,
	/// A pull request's preview could not be made.
	PreviewFailed,
	/// A firewall change was not confirmed and the helper took it back.
	FirewallReverted,
	/// Log forwarding to Loki or an OTLP collector is dropping lines.
	LogExportFailing,
	/// A tailnet sidecar could not start or join.
	TailnetFailed,
	/// An import from Coolify, Dokploy or CapRover stopped on a change that failed.
	ImportFailed,
	/// A team passed 80% of one of its limits.
	QuotaWarning,
	/// A team reached a limit and something was refused.
	QuotaExceeded,
	/// An account was locked after repeated wrong sign-in attempts.
	SignInLocked,
	/// A restore drill could not restore a database's backup, or found it empty or short.
	RestoreDrillFailed,
	/// The WAL of a point-in-time database is piling up in its spool instead of reaching the
	/// backup target.
	PitrArchiveBehind,
	/// A database runs its new major version.
	DatabaseUpgradeSucceeded,
	/// A database's version upgrade failed and the old version still runs.
	DatabaseUpgradeFailed,
	/// A guardrail was set, lifted or taken off.
	PolicyChanged,
}

impl EventKind {
	pub const ALL: [Self; 35] = [
		Self::DeploySucceeded,
		Self::DeployFailed,
		Self::Rollback,
		Self::ServerUnreachable,
		Self::ServerRecovered,
		Self::ServerHealthHeld,
		Self::ServerDown,
		Self::FailoverFailed,
		Self::BackupFailed,
		Self::BackupSucceeded,
		Self::CronFailed,
		Self::CronRecovered,
		Self::Vulnerability,
		Self::DiskHigh,
		Self::CertExpiring,
		Self::ContainerOom,
		Self::CrashLoop,
		Self::ModelCrashed,
		Self::UptimeDown,
		Self::UptimeUp,
		Self::MetricAlert,
		Self::MetricRecovered,
		Self::PreviewFailed,
		Self::FirewallReverted,
		Self::LogExportFailing,
		Self::TailnetFailed,
		Self::ImportFailed,
		Self::QuotaWarning,
		Self::QuotaExceeded,
		Self::SignInLocked,
		Self::RestoreDrillFailed,
		Self::PitrArchiveBehind,
		Self::DatabaseUpgradeSucceeded,
		Self::DatabaseUpgradeFailed,
		Self::PolicyChanged,
	];

	pub fn as_str(self) -> &'static str {
		match self {
			Self::DeploySucceeded => "deploy_succeeded",
			Self::DeployFailed => "deploy_failed",
			Self::Rollback => "rollback",
			Self::ServerUnreachable => "server_unreachable",
			Self::ServerRecovered => "server_recovered",
			Self::ServerHealthHeld => "server_health_held",
			Self::ServerDown => "server_down",
			Self::FailoverFailed => "failover_failed",
			Self::BackupFailed => "backup_failed",
			Self::BackupSucceeded => "backup_succeeded",
			Self::CronFailed => "cron_failed",
			Self::CronRecovered => "cron_recovered",
			Self::Vulnerability => "vulnerability",
			Self::DiskHigh => "disk_high",
			Self::CertExpiring => "cert_expiring",
			Self::ContainerOom => "container_oom",
			Self::CrashLoop => "crash_loop",
			Self::ModelCrashed => "model_crashed",
			Self::UptimeDown => "uptime_down",
			Self::UptimeUp => "uptime_up",
			Self::MetricAlert => "metric_alert",
			Self::MetricRecovered => "metric_recovered",
			Self::PreviewFailed => "preview_failed",
			Self::FirewallReverted => "firewall_reverted",
			Self::LogExportFailing => "log_export_failing",
			Self::TailnetFailed => "tailnet_failed",
			Self::ImportFailed => "import_failed",
			Self::QuotaWarning => "quota_warning",
			Self::QuotaExceeded => "quota_exceeded",
			Self::SignInLocked => "sign_in_locked",
			Self::RestoreDrillFailed => "restore_drill_failed",
			Self::PitrArchiveBehind => "pitr_archive_behind",
			Self::DatabaseUpgradeSucceeded => "database_upgrade_succeeded",
			Self::DatabaseUpgradeFailed => "database_upgrade_failed",
			Self::PolicyChanged => "policy_changed",
		}
	}

	pub fn parse(s: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|k| k.as_str() == s)
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::DeploySucceeded => "Deploy succeeded",
			Self::DeployFailed => "Deploy failed",
			Self::Rollback => "Rollback started",
			Self::ServerUnreachable => "Server unreachable",
			Self::ServerRecovered => "Server recovered",
			Self::ServerHealthHeld => "Servers out of reach together",
			Self::ServerDown => "Server down",
			Self::FailoverFailed => "Failover failed",
			Self::BackupFailed => "Backup failed",
			Self::BackupSucceeded => "Backup succeeded",
			Self::CronFailed => "Cron job failed",
			Self::CronRecovered => "Cron job recovered",
			Self::Vulnerability => "New critical vulnerability",
			Self::DiskHigh => "Disk almost full",
			Self::CertExpiring => "Certificate expiring",
			Self::ContainerOom => "Container out of memory",
			Self::CrashLoop => "Container crashed",
			Self::ModelCrashed => "Model crashed",
			Self::UptimeDown => "Uptime check down",
			Self::UptimeUp => "Uptime check up",
			Self::MetricAlert => "Metric alert",
			Self::MetricRecovered => "Metric alert recovered",
			Self::PreviewFailed => "Preview failed",
			Self::FirewallReverted => "Firewall change reverted",
			Self::LogExportFailing => "Log forwarding failing",
			Self::TailnetFailed => "Private access failed",
			Self::ImportFailed => "Import failed",
			Self::QuotaWarning => "Quota almost used",
			Self::QuotaExceeded => "Quota reached",
			Self::SignInLocked => "Sign-in locked",
			Self::RestoreDrillFailed => "Restore drill failed",
			Self::PitrArchiveBehind => "WAL archive behind",
			Self::DatabaseUpgradeSucceeded => "Database upgraded",
			Self::DatabaseUpgradeFailed => "Database upgrade failed",
			Self::PolicyChanged => "Policy changed",
		}
	}

	/// The heading its checkbox sits under.
	pub fn group(self) -> &'static str {
		match self {
			Self::DeploySucceeded
			| Self::DeployFailed
			| Self::Rollback
			| Self::PreviewFailed
			| Self::DatabaseUpgradeSucceeded
			| Self::DatabaseUpgradeFailed => "Deploys",
			Self::ServerUnreachable
			| Self::ServerRecovered
			| Self::ServerHealthHeld
			| Self::ServerDown
			| Self::FailoverFailed
			| Self::DiskHigh
			| Self::FirewallReverted => "Servers",
			Self::BackupFailed
			| Self::BackupSucceeded
			| Self::RestoreDrillFailed
			| Self::PitrArchiveBehind
			| Self::CronFailed
			| Self::CronRecovered => "Backups and jobs",
			Self::Vulnerability | Self::CertExpiring | Self::SignInLocked | Self::PolicyChanged => {
				"Security"
			}
			Self::ContainerOom | Self::CrashLoop | Self::ModelCrashed | Self::TailnetFailed => {
				"Containers and models"
			}
			Self::UptimeDown | Self::UptimeUp => "Uptime",
			Self::MetricAlert | Self::MetricRecovered => "Metric alerts",
			Self::LogExportFailing => "Logs",
			Self::ImportFailed => "Imports",
			Self::QuotaWarning | Self::QuotaExceeded => "Quotas",
		}
	}

	pub fn severity(self) -> Severity {
		match self {
			Self::DeploySucceeded
			| Self::BackupSucceeded
			| Self::ServerRecovered
			| Self::CronRecovered
			| Self::UptimeUp
			| Self::MetricRecovered
			| Self::DatabaseUpgradeSucceeded
			| Self::PolicyChanged => Severity::Info,
			Self::DeployFailed
			| Self::Rollback
			| Self::BackupFailed
			| Self::RestoreDrillFailed
			| Self::PitrArchiveBehind
			| Self::CronFailed
			| Self::DiskHigh
			| Self::CertExpiring
			| Self::ContainerOom
			| Self::ModelCrashed
			| Self::MetricAlert
			| Self::PreviewFailed
			| Self::FirewallReverted
			| Self::ServerHealthHeld
			| Self::FailoverFailed
			| Self::LogExportFailing
			| Self::TailnetFailed
			| Self::ImportFailed
			| Self::QuotaWarning
			| Self::QuotaExceeded
			| Self::SignInLocked
			| Self::DatabaseUpgradeFailed => Severity::Warning,
			Self::ServerUnreachable
			| Self::ServerDown
			| Self::Vulnerability
			| Self::CrashLoop
			| Self::UptimeDown => Severity::Critical,
		}
	}

	/// For up/down kinds, the name the pair shares: flapping is counted across both.
	pub fn flap_pair(self) -> Option<&'static str> {
		match self {
			Self::ServerUnreachable | Self::ServerRecovered => Some("server"),
			Self::UptimeDown | Self::UptimeUp => Some("uptime"),
			Self::CronFailed | Self::CronRecovered => Some("cron"),
			_ => None,
		}
	}
}

/// Something that happened, ready to be routed. Build one with [`Event::new`] and hand it to
/// [`super::emit`].
#[derive(Debug, Clone)]
pub struct Event {
	pub team: TeamId,
	pub kind: EventKind,
	pub severity: Severity,
	pub project: Option<ProjectId>,
	pub environment: Option<EnvironmentId>,
	/// What it happened to (`app:12`); with the kind it is the dedup key.
	pub subject: String,
	pub title: String,
	pub body: String,
	/// A path inside podkit, such as `/teams/1/projects/2`.
	pub link: Option<String>,
}

impl Event {
	pub fn new(
		team: TeamId,
		kind: EventKind,
		subject: impl Into<String>,
		title: impl Into<String>,
	) -> Self {
		Self {
			team,
			kind,
			severity: kind.severity(),
			project: None,
			environment: None,
			subject: subject.into(),
			title: title.into(),
			body: String::new(),
			link: None,
		}
	}

	#[must_use]
	pub fn body(mut self, body: impl Into<String>) -> Self {
		self.body = body.into();
		self
	}

	#[must_use]
	pub fn scope(mut self, project: ProjectId, environment: Option<EnvironmentId>) -> Self {
		self.project = Some(project);
		self.environment = environment;
		self
	}

	#[must_use]
	pub fn link(mut self, path: impl Into<String>) -> Self {
		self.link = Some(path.into());
		self
	}

	#[must_use]
	pub fn severity(mut self, severity: Severity) -> Self {
		self.severity = severity;
		self
	}

	/// Events with the same key inside the dedup window collapse into one.
	pub fn key(&self) -> String {
		format!("{}:{}", self.kind.as_str(), self.subject)
	}

	/// The key up/down events share, so that flapping is counted across both directions.
	pub fn flap_key(&self) -> Option<String> {
		self.kind
			.flap_pair()
			.map(|pair| format!("{pair}:{}", self.subject))
	}
}

/// Cuts `text` to at most `max` characters, ending in an ellipsis when it was longer.
pub fn clip(text: &str, max: usize) -> String {
	if text.chars().count() <= max {
		return text.to_owned();
	}
	let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
	out.push('…');
	out
}
