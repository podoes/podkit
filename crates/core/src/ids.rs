//! Snowflake id newtypes. Each wraps the `BIGINT` primary key of one table so
//! handlers and store fns cannot mix ids of different resources.

macro_rules! id {
	($($name:ident),+ $(,)?) => {$(
		#[derive(
			Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, sqlx::Type,
		)]
		#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
		#[serde(transparent)]
		#[sqlx(transparent)]
		pub struct $name(pub i64);

		impl $name {
			#[allow(dead_code)]
			pub fn generate() -> Self {
				Self(crypto::generate_id())
			}
		}

		impl std::fmt::Display for $name {
			fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				self.0.fmt(f)
			}
		}
	)+};
}

id!(
	UserId,
	TeamId,
	TeamMemberId,
	RoleId,
	ProjectId,
	EnvironmentId,
	ServerId,
	ApplicationId,
	DeploymentId,
	EnvVarId,
	SharedVarId,
	DomainId,
	VolumeId,
	VolumeSourceId,
	ExternalResourceId,
	BucketId,
	SandboxId,
	DatabaseId,
	BackupTargetId,
	BackupId,
	ControlPlaneBackupId,
	DnsProviderId,
	SecretProviderId,
	CloudflareAccountId,
	ModelFileId,
	ModelId,
	StackId,
	StackServiceId,
	NetworkId,
	SshKeyId,
	PresetId,
	RegistryId,
	ApiTokenId,
	AuditEventId,
	GitProviderId,
	JobId,
	ScanId,
	ScanIgnoreId,
	NotificationChannelId,
	NotificationRuleId,
	NotificationEventId,
	NotificationDeliveryId,
	MetricAlertId,
	CronTaskId,
	CronRunId,
	VolumePolicyId,
	VolumeBackupId,
	VolumeRestoreId,
	RestoreDrillId,
	CloneId,
	PreviewId,
	UptimeCheckId,
	UptimeIncidentId,
	FirewallRuleId,
	TerminalSessionId,
	AuthProviderId,
	IdentityId,
	PasskeyId,
	RecoveryCodeId,
	TeamInviteId,
	MoveId,
	DrainId,
);
