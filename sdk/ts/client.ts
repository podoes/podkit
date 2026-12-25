// Generated from crates/core/openapi.json. Do not edit: see src/openapi/mod.rs.

/** A 64-bit number. Ids are larger than a double holds exactly: those arrive as `bigint`. */
export type Int64 = number | bigint;

const MARK = "\u0000int:";
const STRINGS_AND_LONG_INTEGERS = /"(?:[^"\\]|\\.)*"|(?<![\d.eE+-])-?\d{16,}(?![\d.eE])/g;

/** `JSON.parse`, keeping integers a double would round. */
export function parseJson(text: string): unknown {
	const marked = text.replace(STRINGS_AND_LONG_INTEGERS, (token) =>
		token.startsWith('"') || Number.isSafeInteger(Number(token)) ? token : `"\\u0000int:${token}"`,
	);
	return JSON.parse(marked, (_key, value) =>
		typeof value === "string" && value.startsWith(MARK) ? BigInt(value.slice(MARK.length)) : value,
	);
}

/** `JSON.stringify`, writing a `bigint` as the number it is. */
export function stringifyJson(value: unknown): string {
	return JSON.stringify(value, (_key, v) => (typeof v === "bigint" ? MARK + v : v)).replace(
		/"\\u0000int:(-?\d+)"/g,
		"$1",
	);
}

/** A refused or failed request. */
export class ApiError extends Error {
	status: number;
	/** The body: `{ error, issues? }`, or what some refusals answer instead. */
	body: unknown;

	constructor(status: number, message: string, body: unknown) {
		super(message);
		this.name = "ApiError";
		this.status = status;
		this.body = body;
	}
}

/** One server-sent event; `data` is parsed when it is JSON. */
export type ServerEvent<T> = { event: string; data: T | string };

export type ClientOptions = {
	/** Where podkit is, `https://podkit.example.com`. */
	baseUrl: string;
	/** A session token, or an API token (`pk_…`). */
	token?: string;
	fetch?: typeof fetch;
};

type RequestOptions = {
	body?: unknown;
	contentType?: string;
	query?: Record<string, unknown>;
	headers?: Record<string, unknown>;
};

async function* chunks(response: Response, separator: string): AsyncGenerator<string> {
	const reader = response.body!.pipeThrough(new TextDecoderStream()).getReader();
	let buffer = "";
	try {
		for (;;) {
			const { done, value } = await reader.read();
			if (done) break;
			buffer += value;
			let at: number;
			while ((at = buffer.indexOf(separator)) >= 0) {
				yield buffer.slice(0, at);
				buffer = buffer.slice(at + separator.length);
			}
		}
		if (buffer) yield buffer;
	} finally {
		await reader.cancel();
	}
}

export class Client {
	options: ClientOptions;

	constructor(options: ClientOptions) {
		this.options = options;
	}

	protected url(path: string, query: Record<string, unknown> = {}): URL {
		const url = new URL(this.options.baseUrl.replace(/\/$/, "") + path);
		for (const [name, value] of Object.entries(query)) {
			if (value !== undefined && value !== null) url.searchParams.set(name, String(value));
		}
		return url;
	}

	/** The request as it is, for an answer that is not JSON. Throws `ApiError` unless 2xx. */
	async send(method: string, path: string, request: RequestOptions = {}): Promise<Response> {
		const headers: Record<string, string> = {};
		if (this.options.token) headers.authorization = `Bearer ${this.options.token}`;
		for (const [name, value] of Object.entries(request.headers ?? {})) {
			if (value !== undefined) headers[name] = String(value);
		}
		let body: BodyInit | undefined;
		if (request.body !== undefined) {
			if (request.contentType) headers["content-type"] = request.contentType;
			body =
				request.contentType === "application/json"
					? stringifyJson(request.body)
					: (request.body as BodyInit);
		}
		const response = await (this.options.fetch ?? fetch)(this.url(path, request.query), {
			method,
			headers,
			body,
			// A stream as the body is sent half duplex.
			...(body instanceof ReadableStream ? { duplex: "half" } : {}),
		});
		if (response.ok) return response;
		const text = await response.text();
		let parsed: unknown = text;
		try {
			parsed = parseJson(text);
		} catch {
			// An extractor's refusal is plain text.
		}
		const message = (parsed as { error?: unknown } | null)?.error;
		throw new ApiError(response.status, typeof message === "string" ? message : text, parsed);
	}

	protected async json<T>(method: string, path: string, request?: RequestOptions): Promise<T> {
		const text = await (await this.send(method, path, request)).text();
		return (text ? parseJson(text) : undefined) as T;
	}

	protected async text(method: string, path: string, request?: RequestOptions): Promise<string> {
		return (await this.send(method, path, request)).text();
	}

	protected async empty(method: string, path: string, request?: RequestOptions): Promise<void> {
		await (await this.send(method, path, request)).arrayBuffer();
	}

	protected async *events<T>(
		method: string,
		path: string,
		request?: RequestOptions,
	): AsyncGenerator<ServerEvent<T>> {
		for await (const block of chunks(await this.send(method, path, request), "\n\n")) {
			let event = "message";
			const data: string[] = [];
			for (const line of block.split("\n")) {
				if (line.startsWith("event:")) event = line.slice(6).trim();
				else if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
			}
			// A keep-alive comment has neither.
			if (event === "message" && data.length === 0) continue;
			const text = data.join("\n");
			let parsed: T | string = text;
			try {
				parsed = parseJson(text) as T;
			} catch {
				// Some events carry plain text.
			}
			yield { event, data: parsed };
		}
	}

	protected async *lines<T>(method: string, path: string, request?: RequestOptions): AsyncGenerator<T> {
		for await (const line of chunks(await this.send(method, path, request), "\n")) {
			if (line.trim()) yield parseJson(line) as T;
		}
	}

	/** The address of a WebSocket. A browser cannot send the token; use the session cookie there. */
	protected socket(path: string, query?: Record<string, unknown>): string {
		const url = this.url(path, query);
		url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
		return url.href;
	}
}

export type AcceptInviteRequest = { token: string; };

export type AcceptedInvite = { team_id: Int64; };

export type AccountBody = { account_id: string; api_token: string; name: string; };

/**
 * No token.
 */
export type AccountView = { account_id: string; created_at: string; id: Int64; name: string; };

export type Action = "create" | "update" | "delete";

/**
 * How the actor reached podkit.
 */
export type ActorKind = "user" | "token" | "system" | "mcp";

export type ActorResponse = { kind: ActorKind; name: string | null; token_id: Int64 | null; user_id: Int64 | null; };

export type AddMemberRequest = { email: string; role_id: Int64; };

export type AddedMemberResponse = { role_id: Int64; user_id: Int64; };

export type AddressRequest = { address: string; };

export type AdminMemberResponse = { email: string; name: string; owner: boolean; role: string; user_id: Int64; };

export type AdminPageOfAdminTeamResponse = { items: Array<AdminTeamResponse>; limit: Int64; offset: Int64; total: Int64; };

export type AdminPageOfUserResponse = { items: Array<UserResponse>; limit: Int64; offset: Int64; total: Int64; };

export type AdminTeamResponse = { created_at: string; id: Int64; members: Int64; name: string; owners: Array<string>; servers: Int64; slug: string; suspended: boolean; suspended_at: string | null; usage: Array<AdminUsageResponse>; };

export type AdminUsageResponse = { kind: string; limit: Int64 | null; used: Int64; };

/**
 * Deploy phases.
 */
export type AgentEventsPhase = "cloning" | "building" | "predeploy" | "starting" | "health_check" | "swapping" | "canary" | "unknown";

export type AlertEnabledRequest = { enabled: boolean; };

export type AlertRequest = { duration_minutes: number; enabled?: boolean; metric: string; name: string; resource_id?: Int64 | null; resource_kind?: string | null; scope: string; server_id?: Int64 | null; severity?: Severity; threshold: number; };

export type AlertResponse = { duration_minutes: number; enabled: boolean; firing: boolean; id: Int64; metric: string; name: string; resource_id: Int64 | null; resource_kind: string | null; scope: string; server_id: Int64 | null; severity: Severity; threshold: number; };

/**
 * A volume as one application mounts it.
 */
export type AppVolume = { application_id: Int64; id: Int64; kind: VolumeKind; label: string; mount_path: string; name: string; read_only: boolean; server_id: Int64 | null; source_id: Int64 | null; standalone: boolean; volume_id: Int64; };

/**
 * Never carries `deploy_key`, `git_token` or registry credentials.
 */
export type ApplicationResponse = { build_strategy: string; container_port: number; cpu_limit: number | null; deploy_key_id: Int64 | null; dockerfile_path: string; environment_id: Int64; git_provider_id: Int64 | null; git_ref: string; git_repo: string | null; has_registry_auth: boolean; id: Int64; image: string | null; memory_limit_mb: number | null; name: string; notice?: string | null; project_id: Int64; registry_id: Int64 | null; repo_url: string | null; server_id: Int64; slug: string; source_kind: string; url: string; webhook_secret?: string | null; };

/**
 * What a preset asks, with what the team has to answer it.
 */
export type Asked = { available: Available; name: string; needs: Needs; slug: string; };

/**
 * A project, or one environment of it, that a provider may be used in.
 */
export type Assignment = { environment_id: Int64 | null; project_id: Int64; };

/**
 * A project, or one environment of it, that a provider may be used in.
 */
export type AssignmentInput = { environment_id?: Int64 | null; project_id: Int64; };

export type Attempt = { detail: string; down_since: string; move_id: Int64 | null; outcome: string; };

export type AuditListResponse = { events: Array<EventResponse>; next_before: Int64 | null; };

export type AuthLoginResponse = { token: string; };

export type AuthTokensRevokedResponse = { id: Int64; };

export type AutoUpdateResponse = { bad_digest: string | null; deployed_digest: string | null; deployment_id: Int64 | null; enabled: boolean; frozen_now: boolean; image: string | null; interval: string; last_checked_at: string | null; last_detail: string; last_result: string | null; next_check_at: string | null; remote_digest: string | null; unavailable: string | null; window: WindowBody | null; };

export type AutoUpdateUpdateRequest = { enabled: boolean; interval?: string | null; window?: WindowBodyInput | null; };

export type AvailabilityRequest = { failover_grace_s?: number | null; private_address?: string | null; };

/**
 * The team's servers, SSH keys and registries, by name.
 */
export type Available = { registries: Array<string>; servers: Array<string>; ssh_keys: Array<string>; };

export type AvatarResponse = { url: string; };

/**
 * Lifecycle state of one backup attempt.
 */
export type BackupStatus = "queued" | "running" | "succeeded" | "failed";

export type BackupView = { created_at: string; error: string | null; finished_at: string | null; id: Int64; object_key: string | null; podkit_version: string; sha256: string | null; size_bytes: Int64 | null; status: BackupStatus; target_id: Int64 | null; triggered_by: Int64 | null; };

export type BackupsBackupResponse = { created_at: string; database_id: Int64; error: string | null; finished_at: string | null; id: Int64; object_key: string | null; sha256: string | null; size_bytes: Int64 | null; status: BackupStatus; target_id: Int64 | null; triggered_by: Int64 | null; };

export type BackupsPitrRestoreResponse = { database_id: Int64; status: DatabaseStatus; };

export type BadgeView = { act_now: boolean; counts: ScanningCounts; state: string; };

export type BaseBackupResponse = { error: string | null; finished_at: string | null; id: Int64; key: string | null; sha256: string | null; size: Int64 | null; start_segment: string | null; started_at: string; status: BaseStatus; };

/**
 * Lifecycle state of one base backup.
 */
export type BaseStatus = "queued" | "running" | "succeeded" | "failed";

export type Best = { fit: Fit; recipe_id: string; };

/**
 * The person's answers to [`Needs`].
 */
export type Bindings = { deploy_keys?: Record<string, string>; registries?: Record<string, string>; secrets?: Record<string, string>; servers?: Record<string, string>; };

export type BorrowerResponse = { count: Int64; team: string; };

/**
 * Row of `buckets`. The sealed columns never leave this module in the clear except into a
 * container or a reference.
 */
export type Bucket = { container_id: string | null; created_at: string; domain: string | null; environment_id: Int64; former_domain: string | null; id: Int64; keys_at: string; name: string; public: Public; public_prefix: string; server_id: Int64; size_limit_mb: number; status: BucketStatus; status_message: string | null; used_bytes: Int64 | null; volume_id: Int64; };

export type BucketResponse = { at: Int64; build_minutes: number; cpu_seconds: number; disk_gb_hours: number; egress_bytes: Int64; gpu_hours: number; memory_gb_hours: number; model_tokens: Int64; sandbox_hours: number; };

export type BucketStatus = "pending" | "running" | "stopped" | "failed" | "deleting";

export type BucketsConsolePage = { next: string | null; objects: Array<Object>; };

/**
 * A bucket with what refers to it.
 */
export type BucketsDetail = { backup_targets: Array<TargetUse>; container_id: string | null; created_at: string; domain: string | null; environment_id: Int64; former_domain: string | null; id: Int64; keys_at: string; name: string; needs_redeploy: Array<string>; public: Public; public_prefix: string; server: string; server_id: Int64; size_limit_mb: number; status: BucketStatus; status_message: string | null; used_by: Array<Consumer>; used_bytes: Int64 | null; volume: string; volume_id: Int64; };

export type BulkEnvVarRequest = { text: string; };

export type BulkEnvVarResponse = { errors: Array<BulkLineError>; saved: number; };

/**
 * A line of the text that was skipped: its number and what is wrong, never its content.
 */
export type BulkLineError = { line: number; message: string; };

/**
 * Something of the source project the bundle does not carry.
 */
export type BundleFormatNote = { name: string; reason: string; what: string; };

export type BundleImportPlan = { changes: Array<IacPlanChange>; data: Array<DataPlan>; issues: Array<string>; left_out: Array<BundleFormatNote>; project: string; servers: Record<string, string>; state: BundleImportState; warnings: Array<string>; };

export type BundleImportState = "new" | "resume" | "done";

/**
 * An import refused: nothing was changed.
 */
export type BundleRefused = { error: string; plan: BundleImportPlan; };

/**
 * How a canary ramps up and when it is pulled back: podgate's `podgate.canary` fields.
 */
export type CanaryPolicy = { interval_secs: number; max_error_permille: number; step_percent: number; };

/**
 * A change to the canary: left out keeps it, `null` turns it off, an object turns it on with
 * the fields it names.
 */
export type CanaryUpdate = { canary?: Patch | null; };

/**
 * The policy, what a new one starts from, and why a canary cannot be turned on yet.
 */
export type CanaryView = { canary: CanaryPolicy | null; defaults: CanaryPolicy; refusals: Array<string>; timeout_secs: Int64 | null; };

export type CandidateResponse = { downtime: string; method: Method; method_label: string; movable: boolean; refusals: Array<string>; server: ServerRef; starts: boolean; warnings: Array<string>; };

/**
 * A model of the catalog.
 */
export type CatalogDetail = { active_params_b?: number | null; base_repo: string; family: string; id: string; license: string; name: string; params_b: number; recipes: Array<Recipe>; size_class: SizeClass; suggestions?: Array<Suggestion> | null; tags: Array<Tag>; tier?: Tier | null; };

/**
 * A preset of the catalog: a project file any team can apply ([`crate::presets`]), with
 * what the catalog says about it.
 */
export type CatalogPreset = { description: string; file?: string; id: string; maintainers: Array<string>; name: string; secrets: Record<string, string>; tags: Array<string>; };

export type CatalogSearchResponse = { hits: Array<Hit>; };

export type CategoryCount = { category: string; count: number; };

/**
 * Container Device Interface specs found on the host.
 */
export type Cdi = { available: boolean; devices: Array<string>; };

/**
 * The most a token with the `sandbox` scope may ask of a sandbox. Set when the token is made
 * and never changed; an absent limit does not limit, except editing the allow list, which a
 * ceiling allows only when it says so.
 */
export type Ceiling = { cpu: number | null; edit_allow_list: boolean; lifetime_s: number | null; max_sandboxes: number | null; memory_mb: number | null; network: SandboxNetwork | null; runtimes: Array<string>; };

/**
 * The most a token with the `sandbox` scope may ask of a sandbox. Set when the token is made
 * and never changed; an absent limit does not limit, except editing the allow list, which a
 * ceiling allows only when it says so.
 */
export type CeilingInput = { cpu?: number | null; edit_allow_list?: boolean; lifetime_s?: number | null; max_sandboxes?: number | null; memory_mb?: number | null; network?: SandboxNetwork | null; runtimes?: Array<string>; };

/**
 * What write mode does to one row.
 */
export type ChangeKind = "insert" | "update" | "delete";

export type ChangePasswordRequest = { code?: string | null; current_password: string; new_password: string; };

/**
 * Where a channel sends to.
 */
export type ChannelKind = "discord" | "slack" | "telegram" | "ntfy" | "email" | "webhook";

/**
 * No secret in here: not the URL, the token or the signing key. `hint` is the host.
 */
export type ChannelResponse = { enabled: boolean; hint: string; id: Int64; kind: ChannelKind; last_test_at: string | null; last_test_error: string | null; last_test_ok: boolean | null; name: string; };

/**
 * What a create or an update sets. Empty strings and zeros mean "not set" for the fields the
 * kind does not use.
 */
export type CheckInput = { enabled?: boolean; expected_status?: number; host?: string; interval_secs?: number; keyword?: string; kind: string; method?: string; name: string; port?: number; status_name?: string; status_visible?: boolean; timeout_secs?: number; tls_skip_verify?: boolean; tls_warn_days?: number | null; url?: string; };

/**
 * A check as the API shows it. The target is in here: only members of the team read it.
 */
export type CheckResponse = { auto: boolean; enabled: boolean; expected_status: number; id: Int64; interval_secs: number; keyword: string | null; kind: string; last_checked_at: string | null; last_error: string | null; last_latency_ms: number | null; method: string; name: string; state: string; state_since: string | null; status_name: string | null; status_visible: boolean; target: string; timeout_secs: number; tls_expires_at: string | null; tls_skip_verify: boolean; tls_warn_days: number | null; uptime_percent: number | null; };

export type CloneRequest = { backup_target_id?: Int64 | null; data?: boolean; deploy?: boolean; name: string; secrets?: Secrets; slug: string; };

export type CloneResponse = { created_at: string; environment_id: Int64 | null; finished_at: string | null; id: Int64; job_id: Int64 | null; name: string; options: Options; report: Array<Step>; slug: string; source_name: string; status: CloneStatus; };

/**
 * How far a clone is.
 */
export type CloneStatus = "queued" | "running" | "succeeded" | "failed" | "partial";

/**
 * One column of a table.
 */
export type Column = { data_type: string; key: Int64 | null; kind: ColumnKind; name: string; writable: boolean; };

/**
 * How a column's values are written back.
 */
export type ColumnKind = "number" | "binary" | "text";

export type Command = { cmd: string; cwd?: string | null; env?: Record<string, string>; timeout?: number | null; };

/**
 * What happens when a run is due while the previous one is still going.
 */
export type Concurrency = "skip" | "queue" | "allow";

/**
 * What is sealed in `secret_providers.config`. Not `Debug`: it holds the credential.
 */
export type Config = { client_id: string; credential: string | null; environment: string; mount: string; namespace: string; path: string; prefix: string; project_id: string; role_id: string; url: string; };

/**
 * How to reach a database, password included. Only for callers who may
 * update it.
 */
export type Connection = { database: string; internal_url: string; password: string; pooled_public_url?: string | null; pooled_url?: string | null; public_url?: string | null; username: string; };

/**
 * Whether a volume's owner keeps running while the volume is read.
 */
export type Consistency = "live" | "stop";

/**
 * An application or stack that reads from external resources of its environment.
 */
export type Consumer = { id: Int64; kind: ResourceKind; name: string; variables: Array<Read>; };

/**
 * The limits a container gets when it names none.
 */
export type Container = { build_cpu_millis: Int64; build_memory_mb: Int64; cpu_millis: Int64; memory_mb: Int64; };

export type ContainerBody = { build_cpu_millis?: Int64 | null; build_memory_mb?: Int64 | null; cpu_millis?: Int64 | null; memory_mb?: Int64 | null; };

/**
 * The `data` of a `log` event; an `end` event closes the stream.
 */
export type ContainerLogLine = { line: string; stream: string; };

/**
 * Container state.
 */
export type ContainerState = "created" | "running" | "paused" | "restarting" | "exited" | "dead" | "unknown";

export type ContainerView = { cpu_percent: number | null; created: Int64; id: string; image: string; managed: boolean; mem_used: Int64 | null; name: string; owner: Owner | null; ports: Array<string>; state: ContainerState; };

export type ControlPlaneBackupOverview = { backups: Array<BackupView>; settings: SettingsView | null; };

/**
 * Processor.
 */
export type Cpu = { model: string; threads: number; };

export type CreateApplicationRequest = { build_strategy?: string; container_port: number; cpu_limit?: number | null; deploy_key?: string | null; deploy_key_id?: Int64 | null; dockerfile_path?: string; environment_id?: Int64 | null; generate_deploy_key?: boolean; git_provider_id?: Int64 | null; git_ref?: string; git_repo?: string; git_token?: string | null; image?: string | null; memory_limit_mb?: number | null; name: string; placement?: PlacementPolicy | null; registry_id?: Int64 | null; registry_password?: string | null; registry_username?: string | null; repo_url?: string; server_id?: Int64 | null; slug: string; upload?: boolean; };

/**
 * Everything a channel is made from, as the API and the page post it. Empty strings count as
 * not given.
 */
export type CreateChannelRequest = { api_base?: string; chat_id?: string; kind: ChannelKind; name: string; server?: string; signing_secret?: string; to?: string; token?: string; topic?: string; url?: string; };

export type CreateDatabaseRequest = { cpu_limit?: number | null; engine: DatabasesEngineKind; environment_id?: Int64 | null; memory_limit_mb?: number | null; name: string; placement?: PlacementPolicy | null; public_port?: number | null; server_id?: Int64 | null; version?: string | null; };

export type CreateDomainRequest = { dns_provider_id?: Int64 | null; hostname: string; path_prefix?: string; strip_prefix?: boolean; via_tunnel?: boolean; };

export type CreateKeyRequest = { algorithm?: SshKeysKeygenKind | null; name: string; private_key?: string | null; };

export type CreateProjectRequest = { name: string; slug: string; };

export type CreateRegistryRequest = { name: string; password: string; server_id?: Int64 | null; url: string; username: string; };

export type CreateResponse = { command: Array<string>; deployment_id: Int64 | null; gateway_url: string; id: Int64; name: string; path: string; running: boolean; server_id: Int64; slug: string; transport: Transport; };

export type CreateServerRequest = { generate_key?: boolean; hostname: string; name: string; podman_socket_path?: string; ssh_key_id?: Int64 | null; ssh_port?: number; ssh_private_key?: string | null; ssh_user: string; };

export type CreateStackRequest = { compose_yaml: string; deploy?: boolean; env?: Record<string, string>; environment_id?: Int64 | null; name: string; placement?: PlacementPolicy | null; registry_id?: Int64 | null; server_id?: Int64 | null; };

export type CreateTargetRequest = { access_key_id: string; bucket: string; endpoint: string; name: string; path_style?: boolean; prefix?: string; region: string; secret_access_key: string; };

export type CreateTeamRequest = { logo?: string; name: string; slug: string; };

export type CreateTokenRequest = { expires_in_days?: number | null; name: string; project_ids?: Array<Int64>; sandbox_ceiling?: CeilingInput | null; scopes: Array<string>; };

export type CreateVolumeRequest = { mount_path: string; };

export type Created = { id: Int64; };

/**
 * Never carries the secret or its hash; `CreatedResponse` adds the secret once.
 */
export type CreatedResponse = { created_at: Int64; expires_at: Int64 | null; id: Int64; last_used_at: Int64 | null; name: string; prefix: string; project_ids: Array<Int64>; sandbox_ceiling: Ceiling | null; scopes: Array<string>; secret: string; };

export type Credentials = { code?: string | null; email: string; password: string; };

export type CronCreateRequest = { application_id?: Int64 | null; command: string; concurrency?: Concurrency; enabled?: boolean; environment_id: Int64; image?: string | null; kind: CronKind; max_retries?: number; name: string; retry_backoff_s?: number; schedule: string; server_id?: Int64 | null; timeout_s?: number; timezone?: string; };

/**
 * What a task runs in.
 */
export type CronKind = "exec" | "container";

export type CronUpdateRequest = { command?: string | null; concurrency?: Concurrency | null; enabled?: boolean | null; image?: string | null; max_retries?: number | null; name?: string | null; retry_backoff_s?: number | null; schedule?: string | null; server_id?: Int64 | null; timeout_s?: number | null; timezone?: string | null; };

/**
 * One value as the database prints it; binary values are hexadecimal.
 */
export type DataCell = { cut?: boolean; value: string | null; };

/**
 * One data file of the bundle and what happens to it.
 */
export type DataPlan = { bytes: Int64; restored: boolean; unpacked: Int64; what: string; };

/**
 * The answer to [`DataRequest`].
 */
export type DataResult = { columns: Array<string>; matched?: Int64 | null; rows: Array<Array<DataCell>>; truncated: boolean; };

/**
 * Never carries the stored credentials; `connection` is added by `get_one`
 * for callers allowed to see them.
 */
export type DatabaseResponse = { backup_keep: number; backup_next_run_at: Int64 | null; backup_schedule: string | null; backup_target_id: Int64 | null; connection?: Connection | null; container_id: string | null; cpu_limit: number | null; engine: DatabasesEngineKind; environment_id: Int64; id: Int64; memory_limit_mb: number | null; name: string; pitr_archived_until: Int64 | null; pitr_base_schedule: string; pitr_enabled: boolean; pooler?: PoolerView | null; project_id: Int64; public_port: number | null; server_id: Int64; status: DatabaseStatus; status_message: string | null; version: string; };

/**
 * Lifecycle state of a database.
 */
export type DatabaseStatus = "running" | "stopped" | "pending" | "failed" | "deleting" | "upgrading";

/**
 * One change to one row.
 */
export type DatabasesDataChange = { confirm: string; kind: ChangeKind; old?: Record<string, string | null>; schema: string; set?: Record<string, string | null>; table: string; };

/**
 * A team's settings of the data view.
 */
export type DatabasesDataSettings = { timeout_s: number; write_mode: boolean; };

/**
 * [`proto::Engine`] as a `VARCHAR` column, in the same `snake_case` spelling.
 */
export type DatabasesEngineKind = "postgres" | "mysql" | "mongodb" | "redis";

/**
 * Replaces every editable setting; omitted fields become null (`backup_keep`
 * falls back to its default).
 */
export type DatabasesSettingsRequest = { backup_keep?: number | null; backup_schedule?: string | null; backup_target_id?: Int64 | null; cpu_limit?: number | null; memory_limit_mb?: number | null; pitr_base_schedule?: string | null; pitr_enabled?: boolean | null; public_port?: number | null; };

/**
 * Where an upgrade stands. Written before the step it names.
 */
export type DatabasesUpgradePhase = "queued" | "preparing" | "copying" | "swapped" | "reverting" | "rolling_back" | "done" | "failed" | "rolled_back";

export type DatabasesUpgradePreflightLevel = "pass" | "warning" | "block";

/**
 * What a preflight found.
 */
export type DatabasesUpgradeReport = { bytes: Int64; downtime_secs: Int64; findings: Array<Finding>; from_version: string; to_version: string; };

export type DefaultsBody = { container?: ContainerBody; limits?: Record<string, Int64 | null>; };

export type DefaultsResponse = { container: Container; limits: Record<string, Int64 | null>; };

export type DeleteApplicationResponse = { id: Int64; kept_volumes?: Array<string>; note?: string | null; };

export type DeleteBackupResponse = { id: Int64; };

export type DeleteDomainResponse = { id: Int64; };

export type DeleteEnvVarResponse = { id: Int64; };

export type DeleteExternalResponse = { id: Int64; };

export type DeleteProjectResponse = { id: Int64; };

export type DeleteRegistryResponse = { id: Int64; };

export type DeleteServerResponse = { id: Int64; };

export type DeleteTargetResponse = { id: Int64; };

export type DeleteTeamRequest = { confirm: string; };

export type DeleteVolumeResponse = { id: Int64; };

export type Deleted = { id: Int64; };

export type DeliveriesResponse = { dead: Array<DeliveryResponse>; recent: Array<DeliveryResponse>; };

export type DeliveryResponse = { attempts: number; channel: string; created_at: string; id: Int64; last_error: string | null; sent_at: string | null; status: string; title: string | null; };

/**
 * What the next deploy changes.
 */
export type DeployDiff = { canary: CanaryPolicy | null; env: EnvChanges | null; previous: Previous | null; settings: Array<DeploymentsDiffChange>; source: string; source_was: string | null; };

/**
 * One deployment of an application. `at` is when it started, in unix seconds.
 */
export type DeployMarker = { at: Int64; commit: string | null; id: Int64; status: string; };

export type DeployRequest = { environment_id?: Int64 | null; inputs?: Record<string, string>; model_id?: Int64 | null; name?: string | null; registry_id?: Int64 | null; server_id: Int64; };

/**
 * The outcome of a deploy. Carries no credentials: only the variables that
 * are not secret.
 */
export type Deployed = { credentials: Record<string, string>; deploy_id: Int64; id: Int64; kind: TemplatesKind; name: string; urls: Array<string>; values: Record<string, string>; };

export type DeploymentResponse = { application_id: Int64; commit_sha: string | null; container_id: string | null; error_message: string | null; health?: HealthGateState | null; health_detail?: string | null; id: Int64; image_tag: string | null; promoted_from?: Int64 | null; promoted_from_environment?: string | null; status: DeploymentStatus; };

/**
 * Lifecycle state of a single deployment attempt.
 */
export type DeploymentStatus = "queued" | "building" | "deploying" | "running" | "failed" | "stopped" | "crashed" | "cancelled";

/**
 * One setting that differs. `from` is absent for a setting the last deployment did not have.
 */
export type DeploymentsDiffChange = { from: string | null; name: string; to: string; };

export type DestinationResponse = { id: Int64; name: string; };

export type DetailResponse = { env_keys: Array<string>; latest_job_id: Int64 | null; missing_vars: Array<string>; services: Array<ServiceResponse>; warnings: Array<Warning>; };

/**
 * Space on the filesystem holding `path`.
 */
export type Disk = { free_mb: Int64; path: string; total_mb: Int64; };

/**
 * What a DNS provider needs to answer a challenge, minus its secret.
 */
export type DnsConfig = { algorithm: string; key_name: string; kind: "rfc2136"; server: string; } | { kind: "webhook"; url: string; };

export type DnsProvidersBody = { config: DnsConfig; name: string; secret?: string | null; zones: Array<string>; };

export type DnsProvidersFailure = { error: string; server: string; };

export type DnsProvidersTestBody = { server_id?: Int64 | null; zone?: string | null; };

/**
 * No secret: it goes in once and does not come back out.
 */
export type DnsProvidersView = { config: DnsConfig; created_at: string; has_secret: boolean; id: Int64; name: string; updated_at: string; version: Int64; zones: Array<string>; };

/**
 * How a step of a provider test went.
 */
export type DnsTestStatus = "ok" | "warning" | "failed" | "skipped" | "unknown";

/**
 * One step of a provider test.
 */
export type DnsTestStep = { detail: string; status: DnsTestStatus; step: DnsTestStepKind; };

/**
 * The steps of a provider test, in the order they run.
 */
export type DnsTestStepKind = "reachable" | "zone" | "publish" | "visible" | "remove" | "gone" | "unknown";

export type DomainRequest = { hostname: string; port?: number | null; };

export type DomainResponse = { application_id: Int64; dns_provider_id: Int64 | null; hostname: string; id: Int64; path_prefix: string; strip_prefix: boolean; via_tunnel: boolean; };

export type Done = { action: Action; environment: string | null; kind: IacObjectsKind; name: string; };

export type DrainPlanResponse = { backup_targets: Array<DestinationResponse>; draining_since: string | null; items: Array<FoundResponse>; latest: DrainResponse | null; server: ServerRef; target: ServerRef | null; targets: Array<ServerRef>; };

export type DrainRequest = { backup_target_id?: Int64 | null; target_server_id: Int64; };

export type DrainResponse = { backup_target_id: Int64 | null; created_at: string; finished_at: string | null; id: Int64; report: Array<MovesItem>; server_id: Int64; started_at: string | null; status: DrainStatus; target_server: string; target_server_id: Int64 | null; };

/**
 * Where a drain is. `Partial`: some things moved, some stayed.
 */
export type DrainStatus = "queued" | "running" | "succeeded" | "partial" | "failed" | "cancelled";

export type DrillResponse = { backup_id: Int64 | null; backup_taken_at: string | null; created_at: string; database_id: Int64; duration_ms: Int64 | null; error: string | null; finished_at: string | null; id: Int64; pitr_target: string | null; source_tables: Int64 | null; started_at: string | null; status: DrillStatus; tables_found: Int64 | null; triggered_by: Int64 | null; };

/**
 * Lifecycle of one drill.
 */
export type DrillStatus = "queued" | "running" | "passed" | "failed";

export type EdgeRequest = { server_id?: Int64 | null; };

/**
 * Where an application is served from, for its page and the API.
 */
export type EdgeView = { edge_server_id: Int64 | null; server_id: Int64; };

/**
 * A change to the policy: what is left out stays as it is. A field the API does not know is
 * refused, so a misspelled one cannot read as "saved".
 */
export type EgressChange = { blocked_cidrs?: Array<string> | null; blocked_ports?: Array<number> | null; enabled?: boolean | null; enforcement?: Enforcement | null; max_connections?: number | null; new_per_second?: number | null; };

/**
 * The instance's outbound policy for limited teams.
 */
export type EgressOverview = { blocked_cidrs: Array<string>; blocked_ports: Array<number>; enabled: boolean; enforcement: Enforcement; exempt_teams: Array<TeamView>; max_connections: number; new_per_second: number; servers: Array<ServerView>; };

export type EnableBody = { cloudflare_account_id: Int64; };

export type EnableRequest = { hostname?: string; };

/**
 * What happens to a limited team's container on a server that cannot apply the policy.
 */
export type Enforcement = "required" | "best_effort";

export type EngineInfo = { accepts_extra_args: boolean; context_flag: string; engine: ModelsEnginesEngineKind; formats: Array<Format>; gpu: string; gpu_layers_flag: string | null; gpu_vendor: GpuVendor | null; image: string | null; label: string; port: number; stop_grace_s: number; };

/**
 * The environment variables that differ, by name.
 */
export type EnvChanges = { added: Array<string>; changed: Array<string>; removed: Array<string>; };

export type EnvFileBody = { keys: Array<string>; name: string; };

/**
 * No `value` field: env var values are never returned after creation.
 * Redact-on-read applies the same way `webhook_secret`/deploy keys do:
 * the plaintext round-trips out exactly once, at write time.
 */
export type EnvVarResponse = { application_id: Int64; id: Int64; key: string; };

export type EnvironmentRef = { id: Int64; name: string; slug: string; };

export type EnvironmentResponse = { created_at: string; id: Int64; name: string; position: number; project_id: Int64; slug: string; };

/**
 * The kinds of resource a clone copies.
 */
export type EnvironmentsCloneKind = "application" | "database" | "stack" | "model" | "cron";

/**
 * What a clone would do.
 */
export type EnvironmentsClonePlan = { blanked: number; conflicts: Array<string>; environment_name: string; environment_slug: string; items: Array<EnvironmentsClonePlanItem>; links: number; networks: number; notes: Array<string>; shared_vars: number; skipped_domains: number; };

/**
 * One resource the clone will make.
 */
export type EnvironmentsClonePlanItem = { data: Array<string>; kind: EnvironmentsCloneKind; name: string; new_name: string; new_slug: string | null; notes: Array<string>; url: string | null; };

export type EnvironmentsCreateRequest = { name: string; slug: string; };

export type EnvironmentsDeleteResponse = { id: Int64; };

/**
 * `slug` is optional: omitted keeps the current one.
 */
export type EnvironmentsUpdateRequest = { name: string; slug?: string | null; };

export type ErrorBody = { error: string; issues?: unknown; };

/**
 * One line of an agent stream.
 */
export type ApiEvent = { line: string; stream: Stream; type: "log"; } | { phase: AgentEventsPhase; type: "phase"; } | { bytes: Int64; type: "progress"; } | { commit_sha: string | null; container_id: string; image: string; type: "deployed"; } | { commit_sha: string; image: string; type: "built"; } | { encrypted: boolean; path: string; sha256: string; size: Int64; type: "dump_written"; } | { entries: Int64; path: string; raw_bytes: Int64; sha256: string; size: Int64; type: "volume_dumped"; } | { etags: Array<string>; type: "parts_uploaded"; } | { sha256: string; size: Int64; start_segment: string; type: "base_backed_up"; } | { type: "done"; } | { tables: Int64; type: "tables_counted"; } | { code: Int64; type: "exited"; } | { message: string; type: "failed"; } | { type: "unknown"; };

export type EventKindResponse = { group: string; kind: string; label: string; severity: Severity; };

/**
 * A restart, OOM kill or crash. `at` is unix seconds.
 */
export type EventMarker = { at: Int64; container: string; event: string; exit_code: number | null; };

export type EventResponse = { action: string; actor: ActorResponse; created_at: Int64; diff: unknown; id: Int64; ip: string | null; project_id: Int64 | null; summary: string; target_id: Int64 | null; target_kind: string; user_agent: string | null; };

export type ExemptBody = { exempt: boolean; };

export type ExportBody = { passphrase?: string | null; recipient?: string | null; stop?: boolean; };

export type ExportResponse = { has_authorization: boolean; kind: string; tenant: string | null; url: string; };

/**
 * What of a bucket the internet reaches.
 */
export type Exposure = { domain?: string; prefix?: string; public?: Public; };

export type ExposureResponse = { error: string | null; hostname: string; status: string; url: string | null; };

/**
 * One reading of the extra series. Every figure is optional: a resource has the HTTP ones only
 * when it is routed, the database ones only when it is a database, and so on. `at` is unix
 * seconds; rates are per second.
 */
export type ExtPoint = { at: Int64; bytes_in_rate: number | null; bytes_out_rate: number | null; db_conns: Int64 | null; db_ops_rate: number | null; db_size: Int64 | null; model_req_rate: number | null; p50_ms: number | null; p95_ms: number | null; r2xx_rate: number | null; r3xx_rate: number | null; r4xx_rate: number | null; r5xx_rate: number | null; req_rate: number | null; tokens_rate: number | null; volume_bytes: Int64 | null; vram_bytes: Int64 | null; };

export type Extend = { idle_timeout_s: number; };

/**
 * What to change. A resource is not renamed: references are by name.
 */
export type ExternalResourcesChange = { detail?: string | null; preset?: ExternalResourcesPreset | null; set?: Array<VarInput>; unset?: Array<string>; };

/**
 * Row of `external_resources`.
 */
export type ExternalResourcesDetail = { created_at: string; detail: string; environment_id: Int64; id: Int64; name: string; preset: ExternalResourcesPreset; used_by: Array<Consumer>; variables: Array<VarView>; };

/**
 * Picks the icon and the names a form starts with; nothing else depends on it.
 */
export type ExternalResourcesPreset = "postgres" | "mysql" | "redis" | "mongodb" | "s3" | "custom";

/**
 * Row of `external_resources`.
 */
export type ExternalResourcesSummary = { created_at: string; detail: string; environment_id: Int64; id: Int64; name: string; preset: ExternalResourcesPreset; variables: Array<VarView>; };

/**
 * An object, or entries of one, that exist but are not in the file. With `prune` they are
 * deleted; without it they are left alone and listed here.
 */
export type Extra = { environment: string | null; fields: Array<string>; kind: IacObjectsKind; name: string; };

/**
 * Everything beyond CPU and memory that a resource's charts show.
 */
export type Extras = { deploys: Array<DeployMarker>; events: Array<EventMarker>; points: Array<ExtPoint>; };

export type FailoverRequest = { mode: Mode; };

/**
 * What a person sees about an application's failover.
 */
export type FailoverView = { attempt: Attempt | null; mode: Mode; refusals: Array<string>; };

export type FeedItemResponse = { at: string; body: string; count: number; id: Int64; kind: string; link: string | null; severity: Severity; title: string; unread: boolean; };

export type FeedResponse = { items: Array<FeedItemResponse>; unread: Int64; };

/**
 * One field that differs. `from` is empty for a field that is new, `to` for one that goes.
 * A secret is shown as `(secret)`, never as itself.
 */
export type FieldChange = { field: string; from: unknown; to: unknown; };

export type Finding = { detail: string; level: DatabasesUpgradePreflightLevel; title: string; };

export type FindingView = { act_now: boolean; cvss: number | null; epss: number | null; fixed_version: string | null; ignored: boolean; kev: boolean; package: string; severity: string; url: string | null; version: string; vuln_id: string; };

/**
 * The verdict for one recipe on one server.
 */
export type Fit = { engine: ModelsEnginesEngineKind | null; explanation: string; kind: FitKind; };

/**
 * How a recipe fits a server.
 */
export type FitKind = "gpu_full" | "gpu_plus_ram" | "cpu_only" | "does_not_fit";

export type ForgotPasswordRequest = { email: string; };

/**
 * A weights format.
 */
export type Format = "gguf" | "safetensors" | "colibri";

/**
 * One thing a drain found on the server, and what became of it.
 */
export type FoundResponse = { detail: string | null; id: Int64; kind: ItemKind; method: Method | null; move_id: Int64 | null; name: string; outcome: MovesOutcome; project: string | null; verdict?: VerdictResponse | null; };

export type GitProvidersCreateRequest = { base_url?: string | null; kind: GitProvidersKind; name: string; token: string; workspace?: string | null; };

/**
 * Which kind of git host a provider is.
 */
export type GitProvidersKind = "github_app" | "gitlab" | "gitea" | "bitbucket";

export type GitProvidersTestResponse = { detail: string; login: string; };

export type GitProvidersUsedByResponse = { id: Int64; name: string; project_id: Int64; repo: string; };

/**
 * What a delivery came to: one of these.
 */
export type GithubAnswer = { held?: number | null; ignored?: string | null; pong?: boolean | null; previews?: number | null; queued?: number | null; };

/**
 * One GPU.
 */
export type Gpu = { name: string; vendor: string; vram_mb: Int64; vram_used_mb: Int64 | null; };

/**
 * GPU vendor.
 */
export type GpuVendor = "nvidia" | "amd";

export type GrantRequest = { team_slug: string; };

/**
 * A permission a role may hold, with what it means in words.
 */
export type Grantable = { action: string; label: string; resource: string; };

/**
 * `GET /v1/hardware` response: a snapshot of what the host offers.
 */
export type Hardware = { cdi: Cdi; cpu: Cpu; disks: Array<Disk>; gpus: Array<Gpu>; memory: Memory; };

/**
 * Where a deployment stands with the health gate.
 */
export type HealthGateState = "waiting" | "healthy" | "unhealthy" | "rolled_back";

/**
 * One Hugging Face repo that has GGUF files.
 */
export type Hit = { downloads: Int64; error?: string | null; likes: Int64; repo: string; variants: Array<Variant>; };

/**
 * An image no container uses.
 */
export type HostImage = { id: string; refs: Array<string>; size: Int64; };

/**
 * `GET /v1/host/containers/{id}?reveal=`: one container podkit did not make.
 */
export type HostInspect = { env_names: Array<string>; exit_code: Int64 | null; id: string; image: string; image_id: string; label_names: Array<string>; mounts: Array<HostMount>; name: string; networks: Array<string>; ports: Array<string>; restart_policy: string; secrets: HostSecrets | null; state: ContainerState; };

/**
 * One mount of a container.
 */
export type HostMount = { destination: string; kind: string; read_only: boolean; source: string; };

/**
 * What only a reader who may see secrets gets: any of it can carry one.
 */
export type HostSecrets = { command: Array<string>; entrypoint: Array<string>; env: Array<string>; healthcheck: Array<string>; labels: Array<string>; };

/**
 * A volume no container mounts.
 */
export type HostVolume = { name: string; size: Int64 | null; };

/**
 * An apply that ran: the plan it followed and what happened.
 */
export type IacApplied = { plan: IacPlan; report: IacApplyReport; };

export type IacApplyFailure = { environment: string | null; kind: IacObjectsKind; message: string; name: string; };

/**
 * What an apply did.
 */
export type IacApplyReport = { applied: Array<Done>; deployed: Array<Done>; failed: IacApplyFailure | null; not_run: Array<Done>; };

/**
 * The kinds of object a file describes, in the order they are applied: what the others
 * need comes first.
 */
export type IacObjectsKind = "environment" | "network" | "database" | "model" | "stack" | "app" | "volume" | "cron";

/**
 * The result of comparing a file with a project.
 */
export type IacPlan = { changes: Array<IacPlanChange>; extra: Array<Extra>; issues: Array<Issue>; project: string | null; prune: boolean; summary: IacPlanSummary; unchanged: Array<Ref>; };

export type IacPlanChange = { action: Action; environment: string | null; fields: Array<FieldChange>; kind: IacObjectsKind; name: string; will_redeploy: boolean; };

export type IacPlanSummary = { create: number; delete: number; unchanged: number; update: number; };

export type IdAnswer = { id: Int64; };

export type IgnoreBody = { days: Int64; package?: string | null; reason: string; vuln_id: string; };

export type IgnoreView = { active: boolean; created_at: string; created_by: string | null; expires_at: string; id: Int64; package: string | null; reason: string; vuln_id: string; };

/**
 * A preset to keep.
 */
export type Import = { description?: string; name: string; preset: string; slug?: string | null; };

/**
 * The preview, when this call made it, and what was applied or why nothing was.
 */
export type ImportAnswer = { applied?: Array<Imported> | null; error?: string | null; file?: string | null; id?: string | null; projects?: Array<ProjectPlan> | null; report?: ImportReport | null; source?: ImportersSource | null; };

/**
 * The two files of a template somebody hands in.
 */
export type ImportFiles = { compose: string; template: string; };

export type ImportPreview = { category: string; compose: string; description: string; docs: string | null; gateway: boolean; id: string; kind: string; logo_url: string; maintainers: Array<string>; name: string; official: boolean; origin: string; ram_mb: number | null; services: Array<ServiceInfo>; source: string | null; status: TemplatesStatus; status_note: string | null; tags: Array<string>; upstream: string | null; variables: Array<VariableInfo>; version: string; warnings: Array<string>; website: string | null; };

export type ImportReport = { counts: ImportersCounts; notes: Array<ImportersNote>; parity: Array<Parity>; score_percent: number; };

export type Importable = { containers: number; internal: boolean; name: string; };

/**
 * The result of an import: the projects made, each with its apply.
 */
export type Imported = { applied: IacApplied; project_id: Int64; slug: string; };

export type ImportersBody = { deploy?: boolean; id?: string | null; server?: string; token?: string; url?: string; };

export type ImportersCounts = { apps: number; databases: number; domains: number; environments: number; projects: number; stacks: number; variables: number; volumes: number; };

/**
 * What happened to a setting or an object.
 */
export type ImportersLevel = "unmapped" | "skipped" | "check";

/**
 * One line of the report.
 */
export type ImportersNote = { at: string; kind: ObjectKind; level: ImportersLevel; message: string; };

/**
 * A platform podkit can import from.
 */
export type ImportersSource = "coolify" | "dokploy" | "caprover";

export type IncidentResponse = { ended_at: string | null; error: string | null; started_at: string | null; };

/**
 * Where the value of a variable goes.
 */
export type Inject = { header?: string | null; host: string; };

/**
 * A credential a sandbox uses without reading it.
 */
export type Injected = { header: string; host: string; variable: string; };

export type InviteRequest = { email: string; role_id: Int64; };

export type InviteResponse = { created_at: string; email: string; expired: boolean; expires_at: string; id: Int64; invited_by: string | null; role_id: Int64; role_name: string; };

/**
 * Whether teams see only a folder of their own below the root, or the root itself.
 */
export type Isolation = "per_team" | "whole";

/**
 * A problem that stops an apply: it names what to fix.
 */
export type Issue = { message: string; path: string; };

/**
 * A new or resent invite. `link` is there only when the email was not sent: the caller
 * passes it on, and it is never shown again.
 */
export type IssuedResponse = { created_at: string; email: string; emailed: boolean; expired: boolean; expires_at: string; id: Int64; invited_by: string | null; link: string | null; note: string | null; role_id: Int64; role_name: string; };

/**
 * What sits on a server.
 */
export type ItemKind = "application" | "database" | "bucket" | "stack" | "model" | "model_file" | "cron_task" | "sandbox" | "volume";

export type JoinedResponse = { aliases: Array<string>; created_at: string; environment_id: Int64 | null; id: Int64; imported: boolean; internal: boolean; kind: string; name: string; podman_name: string; server_id: Int64; slug: string; };

/**
 * A key as the API shows it: the public half and who uses it, never the private one.
 */
export type KeyResponse = { algorithm: string; created_at: string; fingerprint: string; id: Int64; last_used_at: string | null; name: string; public_key: string; team_id: Int64; used_by: SshKeysUsageResponse; };

/**
 * One response time of a check; `ms` is `None` for a failed run, which breaks the line.
 */
export type LatencyPoint = { at: Int64; ms: number | null; };

/**
 * A forced delete whose server did not answer: what was left there.
 */
export type LeftBehind = { id: Int64; note: string; };

/**
 * A server lent to the team.
 */
export type Lent = { owner_name: string; server_id: Int64; server_name: string; };

export type LimitsBody = { limits: Record<string, Int64 | null>; };

export type LineResponse = { deployment: Int64 | null; level: string | null; line: string; name: string; server: Int64; service: string; stream: Stream; ts: Int64; };

export type LinkedAppResponse = { application_id: Int64; name: string; project_id: Int64; };

export type LinksLinkRequest = { default?: boolean; model_id: Int64; };

/**
 * No key: it is only ever handed to the application's own deploys.
 */
export type LinksLinkResponse = { is_default: boolean; model_id: Int64; name: string; served_name: string; slug: string; status: ModelStatus; };

/**
 * A model of the catalog.
 */
export type ListEntry = { active_params_b?: number | null; base_repo: string; best?: Best | null; family: string; id: string; license: string; name: string; params_b: number; recipes: Array<Recipe>; size_class: SizeClass; tags: Array<Tag>; tier?: Tier | null; };

export type ListedResponse = { gateway_url: string; id: Int64; links: Int64; name: string; server_id: Int64; slug: string; transport: Transport; };

/**
 * How serious a stored log line says it is. Lines that say nothing count as [`Self::Info`]
 * when a search filters by level.
 */
export type LogLevel = "debug" | "info" | "warn" | "error" | "unknown";

/**
 * One log record. `seq` starts at 1 and is unique and increasing per job.
 */
export type LogLine = { line: string; seq: Int64; stream: Stream; ts: Int64; };

export type LogSearchSearchResponse = { lines: Array<LineResponse>; partial: boolean; truncated: boolean; unreachable: Array<string>; };

/**
 * What a save sets. The `Authorization` value is write-only: empty keeps the one saved.
 */
export type LogSearchSettingsInput = { clear_authorization?: boolean; export_authorization?: string; export_kind?: string; export_tenant?: string; export_url?: string; max_mb: number; request_max_mb?: number | null; retention_days: number; };

export type LogSearchSettingsResponse = { export: ExportResponse | null; max_mb: number; not_forwarded_from: Array<string>; request_max_mb: number; retention_days: number; };

export type MadeProjects = { projects: Array<Imported>; };

export type ManifestRequest = { base_url?: string; name: string; organization?: string; };

export type ManifestResponse = { action: string; manifest: string; };

export type McpServersCreateRequest = { command?: Array<string>; container_port?: number | null; deploy?: boolean; dockerfile_path?: string | null; environment_id?: Int64 | null; git_ref?: string | null; image?: string | null; name: string; path?: string | null; repo_url?: string | null; server_id: Int64; slug?: string | null; transport: string; };

export type McpServersLinkRequest = { mcp_server_id: Int64; };

/**
 * A link as the application sees it. No key: it is only ever handed to the
 * application's own deploys.
 */
export type McpServersLinkResponse = { gateway_url: string; key_variable: string; mcp_server_id: Int64; name: string; slug: string; transport: Transport; url_variable: string; };

export type McpServersServerResponse = { command: Array<string>; gateway_url: string; id: Int64; name: string; path: string; running: boolean; server_id: Int64; slug: string; transport: Transport; };

export type McpServersUpdateRequest = { command?: Array<string> | null; path?: string | null; };

export type McpServersUsageResponse = { key: string; requests_24h: Int64; requests_7d: Int64; };

/**
 * The caller, and for an API token what it may do. Never carries the secret.
 */
export type MeResponse = { email: string; id: Int64; name: string; token: MeToken | null; };

export type MeToken = { id: Int64; project_ids: Array<Int64>; scopes: Array<string>; team_id: Int64; };

/**
 * A decode speed from the engine spike (`docs/spikes/engines.json`).
 */
export type Measured = { decode_tok_s: number; variant: string; };

export type MembersMemberResponse = { avatar_url: string | null; display_name: string; email: string; joined_at: string; role_id: Int64; role_name: string; user_id: Int64; };

export type MembersRevokedResponse = { id: Int64; };

/**
 * One permission, as the API names it.
 */
export type MembersRolesGrant = { action: string; resource: string; };

export type MembershipResponse = { owner: boolean; role: string; team_id: Int64; team_name: string; team_slug: string; };

/**
 * RAM.
 */
export type Memory = { available_mb: Int64; total_mb: Int64; };

/**
 * How an application gets to the other server.
 */
export type Method = "redeploy" | "stop_copy" | "rebuild";

export type MigrateResponse = { moved: Array<string>; redeploy: Array<string>; };

/**
 * Whether an application is rescheduled when its server is down.
 */
export type Mode = "off" | "auto";

/**
 * The HF token is not here and never was: it is not part of the row.
 */
export type ModelFileResponse = { created_at: string; downloaded_bytes: Int64; error: string | null; id: Int64; repo: string; revision: string; selection: Selection; server_id: Int64; status: ModelFileStatus; total_bytes: Int64; updated_at: string; volume_name: string; };

/**
 * Lifecycle state of a model file.
 */
export type ModelFileStatus = "downloading" | "queued" | "ready" | "failed";

export type ModelFilesCreateRequest = { files?: Array<string>; include?: Array<string>; repo: string; revision?: string | null; server_id: Int64; };

export type ModelFilesDeleteResponse = { id: Int64; };

export type ModelResponse = { container_id: string | null; context_size: number; created_at: string; engine: ModelsEnginesEngineKind; environment_id: Int64; error: string | null; extra_args: Array<string>; gpu: boolean; id: Int64; image: string; internal_url: string; memory_limit_mb: number | null; model_files_id: Int64; model_path: string; name: string; port: number; project_id: Int64; served_name: string; server_id: Int64; slug: string; status: ModelStatus; updated_at: string; };

/**
 * Lifecycle state of a model.
 */
export type ModelStatus = "stopped" | "starting" | "running" | "failed" | "removing";

export type ModelsCreateRequest = { context_size?: number | null; engine: ModelsEnginesEngineKind; environment_id?: Int64 | null; extra_args?: Array<string>; gpu?: boolean | null; image?: string | null; memory_limit_mb?: number | null; model_files_id: Int64; model_path?: string | null; name: string; port?: number | null; served_name?: string | null; };

/**
 * The engine of a model, in the same `snake_case` spelling in the API and the
 * `engine` column.
 */
export type ModelsEnginesEngineKind = "llama_cpu" | "llama_cuda" | "llama_vulkan" | "ollama" | "vllm" | "colibri" | "custom";

/**
 * One application that mounts a volume.
 */
export type Mounter = { application: string; application_id: Int64; mount_path: string; read_only: boolean; };

export type MovePlanResponse = { active: MoveResponse | null; application_id: Int64; backup_targets: Array<DestinationResponse>; candidates: Array<CandidateResponse>; server: ServerRef | null; volumes: number; };

export type MoveRequest = { backup_target_id?: Int64 | null; server_id: Int64; };

export type MoveResponse = { application_id: Int64; created_at: string; deployment_id: Int64 | null; drain_id: Int64 | null; error: string | null; finished_at: string | null; from_server: string; from_server_id: Int64 | null; id: Int64; method: Method; started_at: string | null; status: MoveStatus; step: string; to_server: string; to_server_id: Int64 | null; };

/**
 * Where a move is.
 */
export type MoveStatus = "queued" | "running" | "succeeded" | "failed" | "cancelled";

/**
 * One thing a drain found on the server, and what became of it.
 */
export type MovesItem = { detail: string | null; id: Int64; kind: ItemKind; method: Method | null; move_id: Int64 | null; name: string; outcome: MovesOutcome; project: string | null; };

/**
 * What became of one thing in a drain.
 */
export type MovesOutcome = "moved" | "failed" | "pending" | "moving" | "kept" | "skipped";

/**
 * What applying a preset asks of the person.
 */
export type Needs = { deploy_keys: Array<Slot>; generated: Array<string>; registries: Array<Slot>; secrets: Array<string>; servers: Array<Slot>; };

export type NetworkResponse = { created_at: string; environment_id: Int64 | null; id: Int64; imported: boolean; internal: boolean; kind: string; name: string; podman_name: string; server_id: Int64; slug: string; };

export type NetworksAttachRequest = { aliases?: Array<string>; id: Int64; kind: string; };

export type NetworksCreateRequest = { internal?: boolean; name: string; };

export type NetworksImportRequest = { name?: string | null; podman_name: string; };

export type NetworksMemberResponse = { aliases: Array<string>; id: Int64; kind: string; name: string; project_id: Int64; };

/**
 * What a new bucket is made from.
 */
export type NewBucket = { environment_id?: Int64 | null; name: string; server_id?: Int64 | null; size_limit_mb: number; source_id?: Int64 | null; subpath?: string | null; volume_id?: Int64 | null; };

export type NewExternal = { detail?: string; environment_id?: Int64 | null; name: string; preset: ExternalResourcesPreset; variables?: Array<VarInput>; };

/**
 * A preset to keep.
 */
export type NewPreset = { description?: string; name: string; slug?: string | null; };

/**
 * A request to create a sandbox. Everything but what to run has a default.
 */
export type NewSandbox = { allow?: Array<string>; cpu?: number | null; env?: Array<Variable>; idle_timeout_s?: number | null; image?: string | null; lifetime_s?: number | null; memory_mb?: number | null; name?: string | null; network?: SandboxNetwork; pids_limit?: number | null; runtime?: string | null; secrets_environment_id?: Int64 | null; server_id?: Int64 | null; template?: string | null; workspace?: WorkspaceInput; };

export type NewSource = { isolation?: Isolation; name: string; read_only?: boolean | null; relabel?: Relabel; root: string; server_id: Int64; };

export type NewTarget = { name: string; };

export type NewVolumeRequest = { content?: string | null; environment_id?: Int64 | null; kind: VolumeKind; name: string; server_id?: Int64 | null; size_mb?: number | null; source_id?: Int64 | null; subpath?: string | null; };

export type NotificationsSettingsBody = { dedup_minutes: number; quiet_enabled: boolean; quiet_end_min: number; quiet_start_min: number; utc_offset_min: number; };

export type NotificationsTestResponse = { message: string; ok: boolean; };

export type Object = { key: string; modified: string; size: Int64; };

/**
 * What kind of thing a note, or a row of the parity table, is about.
 */
export type ObjectKind = "project" | "environment" | "app" | "database" | "stack" | "variable" | "domain" | "volume" | "other";

export type OfResponse = { available: Array<NetworkResponse>; joined: Array<JoinedResponse>; };

/**
 * A source as a team it is granted to sees it: never the root.
 */
export type Offer = { id: Int64; isolation: Isolation; name: string; read_only: boolean; server: string; server_id: Int64; };

/**
 * What a clone is asked to do beyond copying configuration.
 */
export type Options = { backup_target_id: Int64 | null; data: boolean; deploy: boolean; secrets: Secrets; };

export type OrderRequest = { ids: Array<Int64>; };

/**
 * Where a kept preset came from.
 */
export type Origin = "saved" | "imported";

export type OverviewResponse = { base_backups: Array<BaseBackupResponse>; base_schedule: string; enabled: boolean; restorable_from: string | null; restorable_until: string | null; };

export type OverviewRow = { badge: BadgeView; id: Int64; kind: string; name: string; project_id: Int64; project_name: string; };

/**
 * The resource a podkit container runs, with its names.
 */
export type Owner = { id: Int64; kind: string; name: string; project_id: Int64; project_name: string; team_id: Int64; team_name: string; };

/**
 * How one kind of object fared: made, left out whole, or imported without some setting.
 */
export type Parity = { kind: ObjectKind; mapped: number; skipped: number; unsupported: number; };

export type PasswordChanged = { sessions_ended: Int64; };

/**
 * The fields of a policy a request changes; one left out keeps the stored value, or the
 * default when the application had no canary.
 */
export type Patch = { interval_secs?: number | null; max_error_permille?: number | null; step_percent?: number | null; };

/**
 * A team a server is lent to.
 */
export type PlacementGrantsGrant = { granted_at: string; resources: Int64; team_id: Int64; team_name: string; team_slug: string; };

/**
 * How a resource is placed.
 */
export type PlacementPolicy = "pinned" | "spread" | "binpack";

export type PlannedProjects = { projects: Array<ProjectPlan>; };

export type PoliciesExceptionInput = { reason?: string; resource_id: Int64; resource_kind: PolicyResourceKind; rule: PolicyRuleName; };

export type PoliciesView = { can_edit: boolean; exceptions: Array<PolicyException>; is_instance_admin: boolean; rules: Array<PolicyRule>; violations: Array<PolicyViolation>; };

export type PolicyException = { created_at: string; reason: string; resource_id: Int64; resource_kind: string; rule: string; };

/**
 * Whose rule it is.
 */
export type PolicyLayer = "instance" | "team";

/**
 * What an exception is granted to, and what a violation is listed against.
 */
export type PolicyResourceKind = "application" | "database" | "stack" | "bucket" | "model" | "cron_task" | "git_provider";

export type PolicyRule = { description: string; instance: PolicySetting | null; rule: PolicyRuleName; takes_list: boolean; team: PolicySetting | null; };

/**
 * One row of the table of rules.
 */
export type PolicyRuleName = "no_public_database_ports" | "allowed_registries" | "allowed_git_hosts" | "no_privileged_container_options" | "require_access_rules_on_public_apps";

/**
 * One layer's setting of a rule.
 */
export type PolicySetting = { allowed: Array<string>; enabled: boolean; };

/**
 * One layer's setting of a rule.
 */
export type PolicySettingInput = { allowed?: Array<string>; enabled: boolean; };

/**
 * A resource that breaks a rule.
 */
export type PolicyViolation = { id: Int64; kind: PolicyResourceKind; layer: PolicyLayer; name: string; project_id: Int64 | null; reason: string; rule: PolicyRuleName; };

export type PoolMode = "transaction" | "session";

export type PoolRequest = { server_ids: Array<Int64>; };

/**
 * One server of a pool.
 */
export type PoolServer = { id: Int64; name: string; owned: boolean; };

/**
 * What a `PUT` sets; a field left out takes its default.
 */
export type PoolerInput = { max_client_conn?: number | null; mode?: PoolMode; pool_size?: number | null; public_port?: number | null; };

/**
 * The settings the API and the pages show; no secret.
 */
export type PoolerView = { container_id: string | null; max_client_conn: number; max_client_conn_ceiling: number; max_pool_size: number; mode: PoolMode; pool_size: number; public_port: number | null; status_message: string | null; };

export type Position = { after?: string | null; before?: string | null; offset?: Int64 | null; };

/**
 * An application's pre-deploy setting. An empty command runs nothing.
 */
export type PredeploySettings = { command: string; timeout_secs: number; };

/**
 * What a request changes; a field left out keeps the stored value, an empty command removes it.
 */
export type PredeployUpdate = { command?: string | null; timeout_secs?: number | null; };

export type PresetFailed = { applied: IacApplied; error: string; project_id: Int64; };

export type PresetFile = { preset: string; };

export type PresetFileBody = { preset: string; };

export type PresetRefused = { error: string; plan: IacPlan; };

/**
 * What applying a preset came to.
 */
export type PresetsApplied = { refused: IacPlan; } | { failed: { applied: IacApplied; project_id: Int64; }; } | { done: { applied: IacApplied; project_id: Int64; }; };

/**
 * One kept preset.
 */
export type PresetsPreset = { created_at: string; created_by: Int64 | null; description: string; file?: string; id: Int64; name: string; origin: Origin; slug: string; team_id: Int64; };

/**
 * A preset with the answers to what it asks.
 */
export type PresetsRequest = { answers?: Bindings; deploy?: boolean; preset: string; target: Target; };

export type PreviewResponse = { error: string | null; runs: Array<string>; };

export type Previewed = { file: string; id: string; projects: Array<ProjectPlan>; report: ImportReport; source: ImportersSource; };

/**
 * The deployment the diff is against.
 */
export type Previous = { commit_sha: string | null; deployment: Int64; image_tag: string | null; };

/**
 * The plan of one project of an import.
 */
export type ProjectPlan = { name: string; plan: IacPlan; slug: string; };

export type ProjectResponse = { id: Int64; name: string; slug: string; team_id: Int64; };

export type PromoteRequest = { deployment_id?: Int64 | null; environment_id: Int64; };

export type PromotionDestination = { already_running: boolean; application: PromotionTarget | null; environment: EnvironmentRef; moves_image: boolean; refusal: string | null; };

export type PromotionPlanResponse = { application_id: Int64; destinations: Array<PromotionDestination>; environment: EnvironmentRef; source: PromotionSource | null; };

/**
 * The image a promotion would deploy.
 */
export type PromotionSource = { commit_sha: string | null; deployment_id: Int64; image: string | null; };

/**
 * The application of another environment a promotion would deploy.
 */
export type PromotionTarget = { id: Int64; name: string; running_deployment_id: Int64 | null; running_image: string | null; server_id: Int64; server_name: string; slug: string; };

/**
 * A provider as the API shows it: never a token, a private key or a secret.
 */
export type ProviderResponse = { base_url: string; created_at: string; id: Int64; install_url?: string | null; kind: GitProvidersKind; name: string; push_webhooks: boolean; team_id: Int64; used_by: Array<GitProvidersUsedByResponse>; };

/**
 * The reverse proxy a server runs in front of routed containers.
 */
export type Proxy = "traefik" | "podgate";

export type ProxyRequest = { proxy?: string | null; };

export type ProxyResponse = { error?: string | null; failed_at?: string | null; proxy: Proxy | null; switched: boolean; switching: boolean; };

/**
 * Why a proxy switch has not ended.
 */
export type ProxySwitchBody = { error: string | null; failed_at: string | null; failures: number; gave_up: boolean; };

export type PruneBody = { images?: Array<string>; volumes?: Array<string>; };

/**
 * What a prune did.
 */
export type Pruned = { images: Array<HostImage>; skipped: Array<string>; volumes: Array<HostVolume>; };

/**
 * What of the bucket the internet reaches.
 */
export type Public = "off" | "api" | "read";

export type Pushed = { failed: Array<DnsProvidersFailure>; };

/**
 * What a search asks.
 */
export type Query = { deployment?: Int64 | null; levels?: Array<LogLevel>; limit?: number | null; newest?: boolean; regex?: boolean; services?: Array<string>; since?: Int64 | null; text?: string | null; until?: Int64 | null; };

export type QueryBody = { sql: string; };

export type Queued = { queued: number; };

export type QuotaResponse = { kind: string; label: string; level: string; limit: Int64 | null; percent: Int64; source: string | null; used: Int64; };

export type QuotasUsageResponse = { can_edit: boolean; month: string; quotas: Array<QuotaResponse>; };

export type Read = { key: string; name: string; resource: string; };

/**
 * One way to run a model: an engine, a quantization and the files it needs.
 */
export type Recipe = { engine: ModelsEnginesEngineKind; est_ram_mb: Int64; est_vram_mb: Int64; files: Array<string>; format: Format; id: string; include: Array<string>; measured: Array<Measured>; model_path: string; note?: string | null; quant: string; repo: string; revision: string; total_bytes: Int64; verified: boolean; };

/**
 * What a prune would remove: `POST /v1/host/reclaimable`.
 */
export type Reclaimable = { images: Array<HostImage>; volumes: Array<HostVolume>; };

export type Recording = { enabled: boolean; };

export type Redeploy = { redeploy: boolean; };

export type Ref = { environment: string | null; kind: IacObjectsKind; name: string; };

/**
 * What a refresh brought in.
 */
export type Refreshed = { commit: string; skipped: Array<[string, string]>; templates: number; };

export type Refused = { error: string; plan: IacPlan; };

export type RefusedProjects = { error: string; projects: Array<ProjectPlan>; };

export type RegisterRequest = { email: string; invite?: string | null; name: string; password: string; setup_token?: string | null; };

export type RegistriesLoginResponse = { message: string; ok: boolean; };

/**
 * No `password`: it goes in once and never comes out.
 */
export type RegistryResponse = { created_at: string; id: Int64; name: string; url: string; username: string; };

/**
 * Whether the folder is relabelled for `SELinux`.
 */
export type Relabel = "none" | "shared";

/**
 * What deleting a bucket takes with it.
 */
export type Removal = { delete_data?: string | null; };

export type Removed = { id: Int64; };

export type RenameRequest = { name: string; };

export type RepoPageResponse = { next_page: number | null; repos: Array<RepoResponse>; };

export type RepoResponse = { default_branch: string; full_name: string; private: boolean; };

/**
 * One stored request.
 */
export type RequestEntry = { bytes: Int64; client?: string; duration_ms: number; host: string; method: string; path: string; router: string; status: number; ts: Int64; };

export type RequestLogSearchResponse = { partial: boolean; requests: Array<RequestEntry>; summary: RequestSummary; truncated: boolean; };

/**
 * What a save sets.
 */
export type RequestLogSettingsInput = { client_ip?: string; enabled: boolean; keep_query?: boolean; retention_hours?: number; };

export type RequestLogSettingsResponse = { awaiting_deploy: boolean; client_ip: string; enabled: boolean; keep_query: boolean; retention_hours: number; unavailable: string | null; };

/**
 * Figures over every line that matched, not only the returned ones.
 */
export type RequestSummary = { busiest_path: [string, Int64] | null; errors_5xx: Int64; matched: Int64; p50_ms: number | null; p95_ms: number | null; };

export type ResetPasswordRequest = { password: string; token: string; };

export type ResolvedEnvResponse = { unresolved: Array<string>; variables: Record<string, string>; };

/**
 * The kinds of thing an environment holds. A volume has no run status: it is listed beside
 * the others, not among them ([`environment_view`] leaves it out).
 */
export type ResourceKind = "Application" | "Database" | "Model" | "Stack" | "Volume" | "External" | "Bucket" | "Domain";

/**
 * One reading of an application, database, model, stack or storage bucket. `at` is unix seconds.
 */
export type ResourcePoint = { at: Int64; cpu: number | null; mem: Int64; };

/**
 * What the team still has, and so whether a delete is refused: the counts and the borrowers
 * are what `remove_team` checks, `blockers` its refusal sentences word for word.
 */
export type ResourcesResponse = { applications: Int64; blockers: Array<string>; borrowers: Array<BorrowerResponse>; buckets: Int64; control_plane_backup: boolean; databases: Int64; deletable: boolean; dns_providers: Int64; model_files: Int64; models: Int64; servers: Int64; stacks: Int64; tunnels: Int64; volume_sources: Int64; };

export type Restarted = { job_id: Int64 | null; service: ServiceResponse; };

export type RestoreBody = { confirm: string; mode: RestoreMode; new_volume?: string | null; };

/**
 * Where a restore writes.
 */
export type RestoreMode = "same" | "new";

export type RestoreRequest = { name: string; target_time: string; };

/**
 * Where a restore is, in order. `Succeeded`, `Failed` and `Cancelled` end it.
 */
export type RestoreState = "queued" | "stopping" | "restoring" | "starting" | "succeeded" | "failed" | "cancelled";

export type ResultsResponse = { points: Array<LatencyPoint>; };

/**
 * What a revoke left behind.
 */
export type Revoked = { still_running: Int64; team_name: string; };

/**
 * What a person sends to make or change a role.
 */
export type RoleInput = { name: string; permissions: Array<MembersRolesGrant>; };

export type RoleResponse = { built_in: boolean; id: Int64; members: Int64; name: string; permissions: Array<MembersRolesGrant>; };

export type RollBackRequest = { confirm: string; };

export type RotationResponse = { applications: Array<SshKeysUsedByResponse>; new_key: KeyResponse | null; note?: string | null; old_key_id: Int64; servers: Array<ServerOutcomeResponse>; };

/**
 * One page of a table.
 */
export type RowsResponse = { columns: Array<Column>; next: Position | null; previous: Position | null; rows: Array<Array<DataCell>>; truncated: boolean; };

export type RuleRequest = { channel_ids: Array<Int64>; enabled?: boolean; environment_id?: Int64 | null; kinds: Array<string>; min_severity?: Severity; name: string; project_id?: Int64 | null; };

export type RuleResponse = { channel_ids: Array<Int64>; enabled: boolean; environment_id: Int64 | null; id: Int64; kinds: Array<string>; min_severity: Severity; name: string; project_id: Int64 | null; };

export type RunResponse = { attempt: number; created_at: string; error: string | null; exit_code: number | null; finished_at: string | null; id: Int64; scheduled_for: string | null; started_at: string | null; status: RunStatus; task_id: Int64; trigger: Trigger; };

/**
 * Where a run stands.
 */
export type RunStatus = "queued" | "running" | "succeeded" | "failed" | "cancelled" | "skipped";

export type Runtimes = { runtimes: Array<string>; };

/**
 * Row of `sandboxes`, without its secrets.
 */
export type Sandbox = { allow: Array<string>; cpu_millis: number; created_at: string; created_by: Int64 | null; expires_at: string; id: Int64; idle_s: number; image: string; injections: Array<Injected>; last_activity_at: string; lifetime_s: number; memory_mb: number; name: string; network: SandboxNetworkColumn; pids_limit: number; removed: boolean; runtime: string; server: string | null; server_id: Int64; started_by: string | null; status: SandboxesStatus; status_message: string | null; team_id: Int64; variables: Array<string>; via_token: boolean; workspace: Workspace; };

/**
 * `PUT /v1/sandboxes/{name}/network` body.
 */
export type SandboxAllow = { allow: Array<string>; };

/**
 * One connection the proxy refused. The host is what the sandbox asked for: hostile text.
 */
export type SandboxBlocked = { host: string; port: number; reason: string; };

/**
 * What a command did.
 */
export type SandboxExecResult = { exit_code: Int64; stderr: string; stdout: string; timed_out: boolean; truncated: boolean; };

/**
 * One entry of a directory in a sandbox.
 */
export type SandboxFile = { kind: string; name: string; size: Int64; };

/**
 * `GET /v1/sandboxes/{name}/files` answer.
 */
export type SandboxFiles = { entries: Array<SandboxFile>; truncated: boolean; };

/**
 * What a sandbox may reach.
 */
export type SandboxNetwork = "none" | "allowlist" | "open";

/**
 * [`SandboxNetwork`] as a column.
 */
export type SandboxNetworkColumn = SandboxNetwork;

/**
 * An allow list with what the proxy refused.
 */
export type SandboxesNetwork = { allow: Array<string>; blocked: Int64; injections: Array<Injected>; recent: Array<SandboxBlocked>; };

export type SandboxesStatus = "creating" | "running" | "expired" | "killed" | "failed";

export type SaveRequest = { container: string; keep?: number; pg_database: string; pg_user: string; schedule: string; server_id: Int64; target_id: Int64; };

export type SavedAnswer = { saved: boolean; };

/**
 * The provider, and the servers that did not take it.
 */
export type SavedView = { failed: Array<DnsProvidersFailure>; provider: DnsProvidersView; };

export type ScanFindings = { findings: Array<FindingView>; scan: ScanSummary; };

export type ScanSettingsView = { cpus: number; enabled: boolean; memory_mb: number; retention_days: number; };

/**
 * Where a scan is.
 */
export type ScanStatus = "queued" | "scanning" | "succeeded" | "failed";

export type ScanSummary = { badge: BadgeView; counts: ScanningCounts; db_built: string | null; error: string | null; finished_at: string | null; has_sbom: boolean; id: Int64; image_digest: string; image_ref: string; rescanned_at: string | null; server_id: Int64; started_at: string | null; status: ScanStatus; tools: string | null; };

/**
 * Findings per severity, and how many of them are act-now.
 */
export type ScanningCounts = { act_now: Int64; critical: Int64; high: Int64; low: Int64; medium: Int64; unknown: Int64; };

export type ScanningIgnored = { id: Int64; };

export type ScanningSettingsBody = { cpus: number; enabled: boolean; memory_mb: number; retention_days?: number | null; };

export type ScheduleBody = { schedule?: string | null; };

export type ScheduleResponse = { next_run_at: string | null; schedule: string | null; };

/**
 * What is sealed in `secret_providers.config`. Not `Debug`: it holds the credential.
 */
export type SecretProvidersBody = { assignments?: Array<AssignmentInput>; client_id?: string; credential?: string | null; environment?: string; kind: SecretProvidersKind; mount?: string; name: string; namespace?: string; path?: string; prefix?: string; project_id?: string; role_id?: string; url?: string; };

/**
 * What the pages and the API say about an application's secrets.
 */
export type SecretProvidersDriftStatus = { changed: Array<string>; checked_at: string | null; failed: Array<string>; redeploy: boolean; references: Array<string>; };

export type SecretProvidersKind = "vault" | "infisical" | "openbao";

export type SecretProvidersOutcome = { error?: string | null; id: Int64; ok: boolean; };

export type SecretProvidersTestBody = { reference?: string | null; };

/**
 * Members get names; where it points and how it signs in are for who may change it. The
 * credential goes in once and does not come back out.
 */
export type SecretProvidersView = { assignments: Array<Assignment>; check_failure: string | null; config?: Config | null; has_credential: boolean; id: Int64; kind: SecretProvidersKind; name: string; };

/**
 * What to do with variables that may hold secrets.
 */
export type Secrets = "copy" | "blank";

/**
 * Which files of a repo to download: files matching an `include` glob, plus
 * the explicitly listed `files`. Empty means the whole repo.
 */
export type Selection = { files: Array<string>; include: Array<string>; };

export type ServerOutcomeResponse = { id: Int64; message?: string | null; name: string; status: string; };

/**
 * One reading of a server. `at` is unix seconds. Counters (`net_*`) are bytes
 * since boot.
 */
export type ServerPoint = { at: Int64; cpu: number | null; disk_total: Int64; disk_used: Int64; gpu_util: number | null; mem_total: Int64; mem_used: Int64; net_rx: Int64; net_tx: Int64; vram_used: Int64 | null; };

export type ServerRef = { draining: boolean; id: Int64; name: string; status: ServerStatus; };

/**
 * Connectivity state of a registered server.
 */
export type ServerStatus = "pending" | "active" | "unreachable";

/**
 * One server: whether it enforces the policy, and why not.
 */
export type ServerView = { backend: string | null; builds: boolean; containers: Array<string>; id: Int64; name: string; reason: string | null; state: string; };

/**
 * Where a server is, as far as the control plane can tell.
 */
export type ServersHealthState = "healthy" | "suspect" | "down" | "recovering";

export type ServersHostListing = { containers: Array<ContainerView>; rootless: boolean | null; user: string | null; };

export type ServersServerResponse = { agent_version: string | null; arch: string | null; failover_grace_s: number; hardware: Hardware | null; hardware_at: string | null; health: ServersHealthState | null; health_held_since: string | null; health_since: string | null; host_key_fingerprint: string | null; hostname: string; id: Int64; is_local: boolean; last_seen_at: string | null; name: string; podman_socket_path: string; private_address: string | null; proxy_switch?: ProxySwitchBody | null; ssh_key_id: Int64 | null; ssh_port: number; ssh_user: string | null; status: ServerStatus; status_message: string | null; team_id: Int64; };

export type ServiceInfo = { depends_on: Array<string>; domain_port: number | null; image: string; name: string; volumes: boolean; };

export type ServiceResponse = { container_id: string | null; domain: string | null; domain_port: number | null; health: string | null; id: Int64; image: string; name: string; status: ServiceStatus; status_message: string | null; };

/**
 * State of one service of a stack.
 */
export type ServiceStatus = "pending" | "running" | "stopped" | "failed" | "removing";

export type SessionResponse = { end_reason: string | null; ended_at: Int64 | null; has_transcript: boolean; id: Int64; service: string | null; started_at: Int64; target_id: Int64; target_kind: string; user_id: Int64; };

export type SetTokenRequest = { token: string; };

export type SettingsView = { configured: boolean; container: string; keep: number; next_run_at: string | null; pg_database: string; pg_user: string; schedule: string; server_id: Int64 | null; target_id: Int64 | null; };

/**
 * How serious an event is. A rule's minimum severity filters on it, and quiet hours let
 * only [`Severity::Critical`] through.
 */
export type Severity = "info" | "warning" | "critical";

export type ShowResponse = { exposure: ExposureResponse | null; };

/**
 * How big a model is, by total parameters.
 */
export type SizeClass = "Tiny" | "Small" | "Medium" | "Large";

/**
 * A change to the settings: a field left out keeps what is stored, `sleep_after_s: null` turns
 * sleeping off.
 */
export type SleepUpdate = { sleep_after_s?: number | null; wake_timeout_s?: number | null; };

/**
 * The settings, whether the agent last said it sleeps, and why sleeping cannot be turned on yet.
 */
export type SleepView = { refusals: Array<string>; sleep_after_s: number | null; sleeping: boolean; wake_timeout_s: number; };

/**
 * Something of the team that an object of the preset needs named.
 */
export type Slot = { at: string; suggested: string | null; };

export type SmtpRequest = { from_addr: string; host: string; password?: string; port: number; security: string; username?: string; };

/**
 * No password: only whether one is stored.
 */
export type SmtpResponse = { from_addr: string; has_password: boolean; host: string; port: number; security: string; username: string | null; };

export type SourceResponse = { kind: string; name: string; project: string; service: string; };

/**
 * What a generated key is.
 */
export type SshKeysKeygenKind = "ed25519" | "rsa";

export type SshKeysUsageResponse = { applications: Array<SshKeysUsedByResponse>; servers: Array<SshKeysUsedByResponse>; };

export type SshKeysUsedByResponse = { id: Int64; name: string; project_id?: Int64 | null; };

/**
 * Never carries variable values; `GET` adds the names and the services.
 */
export type StackResponse = { created_at: Int64; detail?: DetailResponse | null; environment_id: Int64; id: Int64; job_id?: Int64 | null; name: string; project_id: Int64; registry_id: Int64 | null; server_id: Int64; slug: string; source: string; status: StackStatus; status_message: string | null; updated_at: Int64; };

/**
 * Lifecycle state of a stack.
 */
export type StackStatus = "pending" | "deploying" | "running" | "stopped" | "failed" | "deleting";

export type StatusPageBody = { enabled: boolean; slug: string; title: string; };

export type StatusPageBodyInput = { enabled: boolean; title?: string; };

/**
 * One line of a clone's report.
 */
export type Step = { detail?: string | null; label: string; status: StepStatus; };

/**
 * State of one step of a clone.
 */
export type StepStatus = "pending" | "running" | "ok" | "failed" | "skipped";

export type StoppedResponse = { applications: number; buckets: number; databases: number; failed: Array<string>; models: number; sandboxes: number; stacks: number; };

/**
 * Origin of a log line.
 */
export type Stream = "stdout" | "stderr" | "system" | "request" | "unknown";

export type SubjectEntry = { scan: ScanSummary | null; service: string | null; };

export type SubjectView = { badge: BadgeView; entries: Array<SubjectEntry>; scanning_on: boolean; };

/**
 * One way to run a model: an engine, a quantization and the files it needs.
 */
export type Suggestion = { engine: ModelsEnginesEngineKind; est_ram_mb: Int64; est_vram_mb: Int64; files: Array<string>; fit: Fit; format: Format; id: string; include: Array<string>; measured: Array<Measured>; model_path: string; note?: string | null; quant: string; repo: string; revision: string; total_bytes: Int64; verified: boolean; };

export type SuspendBody = { stop?: boolean; };

export type SuspendedResponse = { created_at: string; id: Int64; members: Int64; name: string; owners: Array<string>; servers: Int64; slug: string; stopped: StoppedResponse | null; suspended: boolean; suspended_at: string | null; usage: Array<AdminUsageResponse>; };

/**
 * A table or view.
 */
export type TableInfo = { name: string; rows: Int64 | null; schema: string; };

/**
 * What a model is good at.
 */
export type Tag = "coding" | "reasoning" | "vision";

export type TailscaleSettingsRequest = { auth_key?: string; clear_auth_key?: boolean; login_server?: string; tags?: string; };

/**
 * The settings as the API shows them: the auth key is never in them.
 */
export type TailscaleSettingsResponse = { auth_key_set: boolean; login_server: string | null; tags: Array<string>; };

/**
 * Where a preset goes.
 */
export type Target = { new: { name?: string | null; slug?: string | null; }; } | { project: Int64; };

/**
 * No `secret_access_key`: it round-trips out exactly once, at write time.
 */
export type TargetResponse = { access_key_id: string; bucket: string; created_at: string; endpoint: string; id: Int64; name: string; path_style: boolean; prefix: string; region: string; };

/**
 * A backup target that writes into the bucket.
 */
export type TargetUse = { id: Int64; name: string; on_same_server: Array<string>; };

export type TaskResponse = { application: string | null; application_id: Int64 | null; command: string; concurrency: Concurrency; enabled: boolean; environment_id: Int64; id: Int64; image: string | null; kind: CronKind; last_run: RunResponse | null; max_retries: number; name: string; next_run_at: string | null; retry_backoff_s: number; schedule: string; server_id: Int64; timeout_s: number; timezone: string; };

export type Team = { id: Int64; name: string; };

export type TeamDetailResponse = { created_at: string; id: Int64; member_list: Array<AdminMemberResponse>; members: Int64; name: string; owners: Array<string>; resources: ResourcesResponse; servers: Int64; slug: string; suspended: boolean; suspended_at: string | null; usage: Array<AdminUsageResponse>; };

export type TeamView = { id: Int64; name: string; };

export type TeamsTeamResponse = { avatar_url: string | null; id: Int64; logo: string; name: string; slug: string; };

/**
 * One built-in image.
 */
export type Template = { image: string; name: string; };

export type TemplatesDetail = { category: string; description: string; docs: string | null; gateway: boolean; id: string; kind: string; logo_url: string; maintainers: Array<string>; name: string; ram_mb: number | null; services: Array<ServiceInfo>; source: string | null; status: TemplatesStatus; status_note: string | null; tags: Array<string>; upstream: string | null; variables: Array<VariableInfo>; version: string; warnings: Array<string>; website: string | null; };

/**
 * The two files of a template somebody hands in.
 */
export type TemplatesImportRequest = { compose: string; environment_id?: Int64 | null; inputs?: Record<string, string>; model_id?: Int64 | null; name?: string | null; registry_id?: Int64 | null; server_id: Int64; template: string; };

/**
 * What a template became.
 */
export type TemplatesKind = "application" | "stack";

export type TemplatesListResponse = { categories: Array<CategoryCount>; templates: Array<TemplatesSummary>; };

/**
 * Whether a template is known to work.
 */
export type TemplatesStatus = "ok" | "broken" | "unmaintained";

export type TemplatesSummary = { category: string; description: string; gateway: boolean; id: string; kind: string; logo_url: string; maintainers: Array<string>; name: string; ram_mb: number | null; services: number; status: TemplatesStatus; status_note: string | null; tags: Array<string>; version: string; website: string | null; };

export type TestRequest = { server_id?: Int64 | null; };

/**
 * What a test found. Every step that ran says how it went; `ok` is false when one failed or the
 * record may be left behind.
 */
export type Tested = { left_behind: boolean; ok: boolean; record: string; server: string; steps: Array<DnsTestStep>; value: string; zone: string; };

/**
 * chiko's tier list. `S` is best; models without a tier are not ranked.
 */
export type Tier = "S" | "A" | "B" | "C" | "D";

export type TokenBody = { api_token: string; };

/**
 * Never carries the secret or its hash; `CreatedResponse` adds the secret once.
 */
export type TokenResponse = { created_at: Int64; expires_at: Int64 | null; id: Int64; last_used_at: Int64 | null; name: string; prefix: string; project_ids: Array<Int64>; sandbox_ceiling: Ceiling | null; scopes: Array<string>; };

export type TokenStatus = { configured: boolean; };

/**
 * One tool of a server. Everything here is the server's own text: it must be escaped
 * by whoever renders it.
 */
export type Tool = { description: string | null; name: string; params: Array<string>; };

/**
 * What `tools/list` returned.
 */
export type Tools = { server: string | null; tools: Array<Tool>; };

export type TransferBody = { code?: string | null; password: string; user_id: Int64; };

/**
 * How the server's tools are reached inside its container.
 */
export type Transport = "http" | "stdio";

/**
 * Why a run exists.
 */
export type Trigger = "schedule" | "catch_up" | "manual" | "retry";

export type TunnelResponse = { account?: AccountView | null; enabled: boolean; note?: string | null; tunnel_id?: string | null; };

export type UndrainResponse = { draining: boolean; server_id: Int64; };

export type UnitBody = { content: string; name: string; path: string; };

export type UnreadAnswer = { unread: number; };

/**
 * Same shape as `CreateApplicationRequest` minus `server_id` (moving an
 * app to a different server isn't supported, that's a re-provisioning
 * operation, not a config edit). This lets a settings form reuse the
 * create form's fields verbatim, pre-filled from `GET .../applications`.
 */
export type UpdateApplicationRequest = { build_strategy?: string; container_port: number; cpu_limit?: number | null; deploy_key?: string | null; deploy_key_id?: Int64 | null; dockerfile_path?: string; generate_deploy_key?: boolean; git_ref?: string; git_token?: string | null; image?: string | null; memory_limit_mb?: number | null; name: string; registry_id?: Int64 | null; registry_password?: string | null; registry_username?: string | null; repo_url?: string; slug: string; };

/**
 * Everything a channel is made from, as the API and the page post it. Empty strings count as
 * not given.
 */
export type UpdateChannelRequest = { api_base?: string; chat_id?: string; enabled?: boolean | null; name?: string | null; server?: string; signing_secret?: string; to?: string; token?: string; topic?: string; url?: string; };

export type UpdateRegistryRequest = { name: string; password?: string | null; username: string; };

export type UpdateRoleRequest = { role_id: Int64; };

/**
 * Every field is optional; omitted ones stay as they are.
 */
export type UpdateStackRequest = { compose_yaml?: string | null; env?: Record<string, string>; name?: string | null; registry_id?: Int64 | null; unset_env?: Array<string>; };

export type UpgradeRequest = { acknowledge_warnings?: boolean; version: string; };

export type UpgradeStatus = { upgrade: UpgradeView | null; versions: Array<string>; };

export type UpgradeView = { can_roll_back: boolean; error: string | null; finished_at: Int64 | null; from_version: string; kept_until: Int64 | null; kept_version: string | null; phase: DatabasesUpgradePhase; started_at: Int64; to_version: string; };

export type UpsertEnvVarRequest = { key: string; value: string; };

export type UptimeSettingsBody = { auto_checks: boolean; };

export type UserDetailResponse = { created_at: string; email: string; id: Int64; instance_admin: boolean; last_sign_in_at: string | null; memberships: Array<MembershipResponse>; name: string; suspended: boolean; suspended_at: string | null; teams: Int64; two_factor: boolean; };

export type UserResponse = { created_at: string; email: string; id: Int64; instance_admin: boolean; last_sign_in_at: string | null; name: string; suspended: boolean; suspended_at: string | null; teams: Int64; two_factor: boolean; };

/**
 * A variable to set. `value` is the literal, or the secret reference.
 */
export type VarInput = { key: string; source?: VarSource; value: string; };

export type VarSource = "literal" | "secret";

/**
 * A variable as it is read: its name, and for a secret the reference.
 */
export type VarView = { key: string; reference?: string | null; source: VarSource; };

export type Variable = { inject?: Inject | null; key: string; value: string; };

export type VariableInfo = { default: string | null; description: string | null; kind: string; label: string | null; name: string; required: boolean; revealed: boolean; secret: boolean; };

/**
 * One quantization of a repo.
 */
export type Variant = { est_mb: Int64; fit?: Fit | null; model_path: string; quant: string; selection: Selection; shards: number; total_bytes: Int64; };

export type VerdictResponse = { downtime: string; method: Method; method_label: string; movable: boolean; refusals: Array<string>; starts: boolean; warnings: Array<string>; };

export type VersionRequest = { version: string; };

export type ViewBody = { directory: string; env_files: Array<EnvFileBody>; id: Int64; kind: string; mounted_files: Array<string>; name: string; server: string; services: Array<string>; units: Array<UnitBody>; };

export type ViewResponse = { created_at: string; environment_id: Int64 | null; id: Int64; imported: boolean; internal: boolean; kind: string; members: Array<NetworksMemberResponse>; name: string; podman_name: string; server_id: Int64; slug: string; };

/**
 * Row of `volumes`, without the sealed content.
 */
export type Volume = { created_at: string; environment_id: Int64; id: Int64; kind: VolumeKind; name: string; podman_name: string; server_id: Int64 | null; size: number; size_mb: number | null; source: string | null; source_id: Int64 | null; standalone: boolean; subpath: string; };

export type VolumeBackupsBackupResponse = { consistency: Consistency; created_at: string; entries: Int64 | null; error: string | null; finished_at: string | null; id: Int64; object_key: string | null; raw_bytes: Int64 | null; sha256: string | null; size_bytes: Int64 | null; status: BackupStatus; target_id: Int64 | null; triggered_by: Int64 | null; warning: string | null; };

export type VolumeBackupsDeleteResponse = { id: Int64; };

export type VolumeBackupsRestoreResponse = { backup_id: Int64; dest_volume: string; id: Int64; mode: RestoreMode; status: RestoreState; };

export type VolumeBackupsSettingsBody = { consistency?: Consistency | null; keep?: number | null; schedule?: string | null; target_id?: Int64 | null; };

export type VolumeBackupsSettingsResponse = { consistency: Consistency; keep: number; next_run_at: string | null; schedule: string | null; target_id: Int64 | null; };

export type VolumeKind = "data" | "file" | "tmpfs";

/**
 * What may change. The server, root and isolation decide which data a volume sees, so another
 * one is another source.
 */
export type VolumeSourcesChange = { name?: string | null; read_only?: boolean | null; relabel?: Relabel | null; };

/**
 * A row of `volume_sources` with its server's name. The root is the administrator's to see.
 */
export type VolumeSourcesSource = { id: Int64; isolation: Isolation; name: string; read_only: boolean; relabel: Relabel; root: string; server: string; server_id: Int64; };

/**
 * A source as the administrator sees it.
 */
export type VolumeSourcesView = { id: Int64; isolation: Isolation; name: string; read_only: boolean; relabel: Relabel; root: string; server: string; server_id: Int64; teams: Array<Team>; volumes: Int64; };

export type VolumesAttachRequest = { mount_path: string; read_only?: boolean; };

/**
 * What a `PATCH` changes; `None` leaves it.
 */
export type VolumesChange = { content?: string | null; name?: string | null; };

/**
 * One volume in full.
 */
export type VolumesDetail = { content?: string | null; created_at: string; environment_id: Int64; id: Int64; kind: VolumeKind; mounted_by: Array<Mounter>; name: string; podman_name: string; server: string | null; server_id: Int64 | null; size: number; size_mb: number | null; source: string | null; source_id: Int64 | null; standalone: boolean; subpath: string; };

/**
 * A volume with who mounts it.
 */
export type VolumesSummary = { created_at: string; environment_id: Int64; id: Int64; kind: VolumeKind; mounted_by: Array<Mounter>; name: string; podman_name: string; server_id: Int64 | null; size: number; size_mb: number | null; source: string | null; source_id: Int64 | null; standalone: boolean; subpath: string; };

/**
 * Something ignored or approximated; the stack still deploys.
 */
export type Warning = { message: string; path: string; service: string | null; };

/**
 * What a push came to: a deployment, or why none was made yet; empty when queued.
 */
export type WebhookAnswer = { deployment?: Int64 | null; held?: string | null; preview?: boolean | null; };

export type WebhooksIgnored = { ignored: boolean; reason?: string | null; };

export type WindowBody = { end: string; start: string; utc_offset_minutes: Int64; };

export type WindowBodyInput = { end: string; start: string; utc_offset_minutes?: Int64; };

/**
 * Where files go beside the image's own filesystem.
 */
export type Workspace = { kind: "none"; } | { kind: "tmpfs"; path: string; size_mb: number; } | { kind: "volume"; path: string; volume_id: Int64; } | { kind: "source"; path: string; source_id: Int64; subpath: string; writable: boolean; };

/**
 * Where files go beside the image's own filesystem.
 */
export type WorkspaceInput = { kind: "none"; } | { kind: "tmpfs"; path?: string; size_mb: number; } | { kind: "volume"; path?: string; volume_id: Int64; } | { kind: "source"; path?: string; source_id: Int64; subpath?: string; writable?: boolean; };

/** One method per operation of the API. */
export class Podkit extends Client {
	/**
	 * `POST /api/v1/auth/invites/accept`
	 */
	authAcceptInvite(body: AcceptInviteRequest): Promise<AcceptedInvite> {
		return this.json<AcceptedInvite>("POST", `/api/v1/auth/invites/accept`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/auth/login`
	 */
	authLogin(body: Credentials): Promise<AuthLoginResponse> {
		return this.json<AuthLoginResponse>("POST", `/api/v1/auth/login`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/auth/logout`
	 */
	authLogout(): Promise<void> {
		return this.empty("POST", `/api/v1/auth/logout`);
	}

	/**
	 * `POST /api/v1/auth/password`
	 */
	authChangePassword(body: ChangePasswordRequest): Promise<PasswordChanged> {
		return this.json<PasswordChanged>("POST", `/api/v1/auth/password`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/auth/password/forgot`
	 */
	authForgotPassword(body: ForgotPasswordRequest): Promise<void> {
		return this.empty("POST", `/api/v1/auth/password/forgot`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/auth/password/reset`
	 */
	authResetPassword(body: ResetPasswordRequest): Promise<void> {
		return this.empty("POST", `/api/v1/auth/password/reset`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/auth/register`
	 */
	authRegister(body: RegisterRequest): Promise<void> {
		return this.empty("POST", `/api/v1/auth/register`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/catalog`
	 */
	catalogList(query: { server_id?: Int64 | null; size_class?: "Tiny" | "Small" | "Medium" | "Large" | null; tag?: "coding" | "reasoning" | "vision" | null; tier?: "S" | "A" | "B" | "C" | "D" | null } = {}): Promise<Array<ListEntry>> {
		return this.json<Array<ListEntry>>("GET", `/api/v1/catalog`, { query });
	}

	/**
	 * `GET /api/v1/catalog/{model_id}`
	 */
	catalogShow(modelId: string, query: { server_id?: Int64 | null; size_class?: "Tiny" | "Small" | "Medium" | "Large" | null; tag?: "coding" | "reasoning" | "vision" | null; tier?: "S" | "A" | "B" | "C" | "D" | null } = {}): Promise<CatalogDetail> {
		return this.json<CatalogDetail>("GET", `/api/v1/catalog/${encodeURIComponent(String(modelId))}`, { query });
	}

	/**
	 * `GET /api/v1/huggingface/search`
	 */
	catalogHfSearch(query: { limit?: number | null; q: string; server_id?: Int64 | null }): Promise<CatalogSearchResponse> {
		return this.json<CatalogSearchResponse>("GET", `/api/v1/huggingface/search`, { query });
	}

	/**
	 * `POST /api/v1/instance/admin/transfer`
	 */
	adminTransfer(body: TransferBody): Promise<void> {
		return this.empty("POST", `/api/v1/instance/admin/transfer`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/instance/control-plane-backup`
	 */
	controlPlaneBackupOverview(): Promise<ControlPlaneBackupOverview> {
		return this.json<ControlPlaneBackupOverview>("GET", `/api/v1/instance/control-plane-backup`);
	}

	/**
	 * `PUT /api/v1/instance/control-plane-backup`
	 */
	controlPlaneBackupSave(body: SaveRequest): Promise<SettingsView> {
		return this.json<SettingsView>("PUT", `/api/v1/instance/control-plane-backup`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/instance/control-plane-backup/run`
	 */
	controlPlaneBackupRun(): Promise<BackupView> {
		return this.json<BackupView>("POST", `/api/v1/instance/control-plane-backup/run`);
	}

	/**
	 * `GET /api/v1/instance/egress`
	 */
	egressOverview(): Promise<EgressOverview> {
		return this.json<EgressOverview>("GET", `/api/v1/instance/egress`);
	}

	/**
	 * `PUT /api/v1/instance/egress`
	 */
	egressChange(body: EgressChange): Promise<EgressOverview> {
		return this.json<EgressOverview>("PUT", `/api/v1/instance/egress`, { body, contentType: "application/json" });
	}

	/**
	 * `PUT /api/v1/instance/egress/teams/{team_id}`
	 */
	egressExempt(teamId: Int64, body: ExemptBody): Promise<EgressOverview> {
		return this.json<EgressOverview>("PUT", `/api/v1/instance/egress/teams/${encodeURIComponent(String(teamId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `PUT /api/v1/instance/policies/{rule}`
	 */
	policiesSetInstance(rule: string, body: PolicySettingInput): Promise<void> {
		return this.empty("PUT", `/api/v1/instance/policies/${encodeURIComponent(String(rule))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/instance/quota-defaults`
	 */
	quotasGetDefaults(): Promise<DefaultsResponse> {
		return this.json<DefaultsResponse>("GET", `/api/v1/instance/quota-defaults`);
	}

	/**
	 * `PUT /api/v1/instance/quota-defaults`
	 */
	quotasPutDefaults(body: DefaultsBody): Promise<DefaultsResponse> {
		return this.json<DefaultsResponse>("PUT", `/api/v1/instance/quota-defaults`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/instance/teams`
	 */
	adminListTeams(query: { limit?: Int64 | null; offset?: Int64 | null; q?: string | null } = {}): Promise<AdminPageOfAdminTeamResponse> {
		return this.json<AdminPageOfAdminTeamResponse>("GET", `/api/v1/instance/teams`, { query });
	}

	/**
	 * `DELETE /api/v1/instance/teams/{team_id}`
	 */
	adminDeleteTeam(teamId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/instance/teams/${encodeURIComponent(String(teamId))}`);
	}

	/**
	 * `GET /api/v1/instance/teams/{team_id}`
	 */
	adminGetTeam(teamId: Int64): Promise<TeamDetailResponse> {
		return this.json<TeamDetailResponse>("GET", `/api/v1/instance/teams/${encodeURIComponent(String(teamId))}`);
	}

	/**
	 * `POST /api/v1/instance/teams/{team_id}/suspend`
	 */
	adminSuspendTeam(teamId: Int64, body?: SuspendBody): Promise<SuspendedResponse> {
		return this.json<SuspendedResponse>("POST", `/api/v1/instance/teams/${encodeURIComponent(String(teamId))}/suspend`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/instance/teams/{team_id}/unsuspend`
	 */
	adminUnsuspendTeam(teamId: Int64): Promise<AdminTeamResponse> {
		return this.json<AdminTeamResponse>("POST", `/api/v1/instance/teams/${encodeURIComponent(String(teamId))}/unsuspend`);
	}

	/**
	 * `GET /api/v1/instance/users`
	 */
	adminListUsers(query: { limit?: Int64 | null; offset?: Int64 | null; q?: string | null } = {}): Promise<AdminPageOfUserResponse> {
		return this.json<AdminPageOfUserResponse>("GET", `/api/v1/instance/users`, { query });
	}

	/**
	 * `DELETE /api/v1/instance/users/{user_id}`
	 */
	adminDeleteUser(userId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/instance/users/${encodeURIComponent(String(userId))}`);
	}

	/**
	 * `GET /api/v1/instance/users/{user_id}`
	 */
	adminGetUser(userId: Int64): Promise<UserDetailResponse> {
		return this.json<UserDetailResponse>("GET", `/api/v1/instance/users/${encodeURIComponent(String(userId))}`);
	}

	/**
	 * `POST /api/v1/instance/users/{user_id}/reset-second-factor`
	 */
	adminResetSecondFactor(userId: Int64): Promise<UserResponse> {
		return this.json<UserResponse>("POST", `/api/v1/instance/users/${encodeURIComponent(String(userId))}/reset-second-factor`);
	}

	/**
	 * `POST /api/v1/instance/users/{user_id}/suspend`
	 */
	adminSuspendUser(userId: Int64): Promise<UserResponse> {
		return this.json<UserResponse>("POST", `/api/v1/instance/users/${encodeURIComponent(String(userId))}/suspend`);
	}

	/**
	 * `POST /api/v1/instance/users/{user_id}/unsuspend`
	 */
	adminUnsuspendUser(userId: Int64): Promise<UserResponse> {
		return this.json<UserResponse>("POST", `/api/v1/instance/users/${encodeURIComponent(String(userId))}/unsuspend`);
	}

	/**
	 * `GET /api/v1/instance/volume-sources`
	 */
	volumeSourcesList(): Promise<Array<VolumeSourcesView>> {
		return this.json<Array<VolumeSourcesView>>("GET", `/api/v1/instance/volume-sources`);
	}

	/**
	 * `POST /api/v1/instance/volume-sources`
	 */
	volumeSourcesCreate(body: NewSource): Promise<VolumeSourcesSource> {
		return this.json<VolumeSourcesSource>("POST", `/api/v1/instance/volume-sources`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/instance/volume-sources/{source_id}`
	 */
	volumeSourcesRemove(sourceId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/instance/volume-sources/${encodeURIComponent(String(sourceId))}`);
	}

	/**
	 * `PATCH /api/v1/instance/volume-sources/{source_id}`
	 */
	volumeSourcesUpdate(sourceId: Int64, body: VolumeSourcesChange): Promise<VolumeSourcesSource> {
		return this.json<VolumeSourcesSource>("PATCH", `/api/v1/instance/volume-sources/${encodeURIComponent(String(sourceId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/instance/volume-sources/{source_id}/grants/{team_id}`
	 */
	volumeSourcesRevoke(sourceId: Int64, teamId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/instance/volume-sources/${encodeURIComponent(String(sourceId))}/grants/${encodeURIComponent(String(teamId))}`);
	}

	/**
	 * `PUT /api/v1/instance/volume-sources/{source_id}/grants/{team_id}`
	 */
	volumeSourcesGrant(sourceId: Int64, teamId: Int64): Promise<void> {
		return this.empty("PUT", `/api/v1/instance/volume-sources/${encodeURIComponent(String(sourceId))}/grants/${encodeURIComponent(String(teamId))}`);
	}

	/**
	 * `POST /api/v1/instance/volume-sources/{source_id}/test`
	 */
	volumeSourcesTest(sourceId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/instance/volume-sources/${encodeURIComponent(String(sourceId))}/test`);
	}

	/**
	 * `GET /api/v1/me`
	 */
	authMe(): Promise<MeResponse> {
		return this.json<MeResponse>("GET", `/api/v1/me`);
	}

	/**
	 * `DELETE /api/v1/me/avatar`
	 */
	avatarsDeleteMe(): Promise<void> {
		return this.empty("DELETE", `/api/v1/me/avatar`);
	}

	/**
	 * `PUT /api/v1/me/avatar`
	 */
	avatarsPutMe(body: BodyInit): Promise<AvatarResponse> {
		return this.json<AvatarResponse>("PUT", `/api/v1/me/avatar`, { body });
	}

	/**
	 * `GET /api/v1/openapi.json`
	 */
	openapiServe(): Promise<unknown> {
		return this.json<unknown>("GET", `/api/v1/openapi.json`);
	}

	/**
	 * `GET /api/v1/permissions`
	 */
	membersListPermissions(): Promise<Array<Grantable>> {
		return this.json<Array<Grantable>>("GET", `/api/v1/permissions`);
	}

	/**
	 * `GET /api/v1/teams`
	 */
	teamsList(): Promise<Array<TeamsTeamResponse>> {
		return this.json<Array<TeamsTeamResponse>>("GET", `/api/v1/teams`);
	}

	/**
	 * `POST /api/v1/teams`
	 */
	teamsCreate(body: CreateTeamRequest): Promise<TeamsTeamResponse> {
		return this.json<TeamsTeamResponse>("POST", `/api/v1/teams`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}`
	 */
	teamsRemove(teamId: Int64, body?: DeleteTeamRequest, query: { confirm?: string | null } = {}): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}`, { body, contentType: "application/json", query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/api-tokens`
	 */
	authTokensList(teamId: Int64): Promise<Array<TokenResponse>> {
		return this.json<Array<TokenResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/api-tokens`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/api-tokens`
	 */
	authTokensCreate(teamId: Int64, body: CreateTokenRequest): Promise<CreatedResponse> {
		return this.json<CreatedResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/api-tokens`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/api-tokens/{token_id}`
	 */
	authTokensRevoke(teamId: Int64, tokenId: Int64): Promise<AuthTokensRevokedResponse> {
		return this.json<AuthTokensRevokedResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/api-tokens/${encodeURIComponent(String(tokenId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/audit`
	 */
	auditList(teamId: Int64, query: { action?: string | null; actor?: Int64 | null; actor_kind?: string | null; before?: Int64 | null; limit?: Int64 | null; since?: string | null; target_id?: Int64 | null; target_kind?: string | null; until?: string | null } = {}): Promise<AuditListResponse> {
		return this.json<AuditListResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/audit`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/audit/export`
	 */
	auditExport(teamId: Int64, query: { action?: string | null; actor?: Int64 | null; actor_kind?: string | null; before?: Int64 | null; limit?: Int64 | null; since?: string | null; target_id?: Int64 | null; target_kind?: string | null; until?: string | null } = {}): Promise<Response> {
		return this.send("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/audit/export`, { query });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/avatar`
	 */
	avatarsDeleteTeam(teamId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/avatar`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/avatar`
	 */
	avatarsPutTeam(teamId: Int64, body: BodyInit): Promise<AvatarResponse> {
		return this.json<AvatarResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/avatar`, { body });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/backup-targets`
	 */
	backupsTargetsList(teamId: Int64): Promise<Array<TargetResponse>> {
		return this.json<Array<TargetResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/backup-targets`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/backup-targets`
	 */
	backupsTargetsCreate(teamId: Int64, body: CreateTargetRequest): Promise<TargetResponse> {
		return this.json<TargetResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/backup-targets`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/backup-targets/{target_id}`
	 */
	backupsTargetsRemove(teamId: Int64, targetId: Int64): Promise<DeleteTargetResponse> {
		return this.json<DeleteTargetResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/backup-targets/${encodeURIComponent(String(targetId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/bundles/apply`
	 */
	bundleApply(teamId: Int64, body: BodyInit, headers: { "x-podkit-bundle": string }): AsyncGenerator<ApiEvent> {
		return this.lines<ApiEvent>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/bundles/apply`, { body, contentType: "application/octet-stream", headers });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/bundles/plan`
	 */
	bundlePlan(teamId: Int64, body: BodyInit, headers: { "x-podkit-bundle": string }): Promise<BundleImportPlan> {
		return this.json<BundleImportPlan>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/bundles/plan`, { body, contentType: "application/octet-stream", headers });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/cloudflare-accounts`
	 */
	cloudflareList(teamId: Int64): Promise<Array<AccountView>> {
		return this.json<Array<AccountView>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/cloudflare-accounts`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/cloudflare-accounts`
	 */
	cloudflareCreate(teamId: Int64, body: AccountBody): Promise<AccountView> {
		return this.json<AccountView>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/cloudflare-accounts`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/cloudflare-accounts/{id}`
	 */
	cloudflareRemove(teamId: Int64, id: Int64): Promise<Removed> {
		return this.json<Removed>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/cloudflare-accounts/${encodeURIComponent(String(id))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/cloudflare-accounts/{id}/token`
	 */
	cloudflareReplaceToken(teamId: Int64, id: Int64, body: TokenBody): Promise<AccountView> {
		return this.json<AccountView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/cloudflare-accounts/${encodeURIComponent(String(id))}/token`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/database-data`
	 */
	databasesDataGetSettings(teamId: Int64): Promise<DatabasesDataSettings> {
		return this.json<DatabasesDataSettings>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/database-data`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/database-data`
	 */
	databasesDataPutSettings(teamId: Int64, body: DatabasesDataSettings): Promise<DatabasesDataSettings> {
		return this.json<DatabasesDataSettings>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/database-data`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/dns-providers`
	 */
	dnsProvidersList(teamId: Int64): Promise<Array<DnsProvidersView>> {
		return this.json<Array<DnsProvidersView>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/dns-providers`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/dns-providers`
	 */
	dnsProvidersCreate(teamId: Int64, body: DnsProvidersBody): Promise<SavedView> {
		return this.json<SavedView>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/dns-providers`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/dns-providers/resend`
	 */
	dnsProvidersResend(teamId: Int64): Promise<Pushed> {
		return this.json<Pushed>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/dns-providers/resend`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/dns-providers/{id}`
	 */
	dnsProvidersRemove(teamId: Int64, id: Int64): Promise<Pushed> {
		return this.json<Pushed>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/dns-providers/${encodeURIComponent(String(id))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/dns-providers/{id}`
	 */
	dnsProvidersUpdate(teamId: Int64, id: Int64, body: DnsProvidersBody): Promise<SavedView> {
		return this.json<SavedView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/dns-providers/${encodeURIComponent(String(id))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/dns-providers/{id}/test`
	 */
	dnsProvidersTest(teamId: Int64, id: Int64, body?: DnsProvidersTestBody): Promise<Tested> {
		return this.json<Tested>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/dns-providers/${encodeURIComponent(String(id))}/test`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/git-providers`
	 */
	gitProvidersList(teamId: Int64): Promise<Array<ProviderResponse>> {
		return this.json<Array<ProviderResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/git-providers`
	 */
	gitProvidersCreate(teamId: Int64, body: GitProvidersCreateRequest): Promise<ProviderResponse> {
		return this.json<ProviderResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/git-providers/github/manifest`
	 */
	gitProvidersManifest(teamId: Int64, body: ManifestRequest): Promise<ManifestResponse> {
		return this.json<ManifestResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers/github/manifest`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/git-providers/{provider_id}`
	 */
	gitProvidersRemove(teamId: Int64, providerId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers/${encodeURIComponent(String(providerId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/git-providers/{provider_id}`
	 */
	gitProvidersShow(teamId: Int64, providerId: Int64): Promise<ProviderResponse> {
		return this.json<ProviderResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers/${encodeURIComponent(String(providerId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/git-providers/{provider_id}/branches`
	 */
	gitProvidersBranches(teamId: Int64, providerId: Int64, query: { repo: string }): Promise<Array<string>> {
		return this.json<Array<string>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers/${encodeURIComponent(String(providerId))}/branches`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/git-providers/{provider_id}/repos`
	 */
	gitProvidersRepos(teamId: Int64, providerId: Int64, query: { page?: number; q?: string } = {}): Promise<RepoPageResponse> {
		return this.json<RepoPageResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers/${encodeURIComponent(String(providerId))}/repos`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/git-providers/{provider_id}/test`
	 */
	gitProvidersTest(teamId: Int64, providerId: Int64): Promise<GitProvidersTestResponse> {
		return this.json<GitProvidersTestResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/git-providers/${encodeURIComponent(String(providerId))}/test`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/huggingface-token`
	 */
	modelFilesTokenRemove(teamId: Int64): Promise<TokenStatus> {
		return this.json<TokenStatus>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/huggingface-token`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/huggingface-token`
	 */
	modelFilesTokenStatus(teamId: Int64): Promise<TokenStatus> {
		return this.json<TokenStatus>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/huggingface-token`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/huggingface-token`
	 */
	modelFilesTokenSet(teamId: Int64, body: SetTokenRequest): Promise<TokenStatus> {
		return this.json<TokenStatus>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/huggingface-token`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/import/apply`
	 */
	iacImportApply(teamId: Int64, body: BodyInit, query: { deploy?: boolean | null; prune?: boolean | null } = {}): Promise<MadeProjects> {
		return this.json<MadeProjects>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/import/apply`, { body, contentType: "application/toml", query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/import/plan`
	 */
	iacImportPlan(teamId: Int64, body: BodyInit, query: { deploy?: boolean | null; prune?: boolean | null } = {}): Promise<PlannedProjects> {
		return this.json<PlannedProjects>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/import/plan`, { body, contentType: "application/toml", query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/importers/{source}/apply`
	 */
	importersApply(teamId: Int64, source: string, body: ImportersBody): Promise<ImportAnswer> {
		return this.json<ImportAnswer>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/importers/${encodeURIComponent(String(source))}/apply`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/importers/{source}/plan`
	 */
	importersPlan(teamId: Int64, source: string, body: ImportersBody): Promise<Previewed> {
		return this.json<Previewed>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/importers/${encodeURIComponent(String(source))}/plan`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/invites`
	 */
	membersListInvites(teamId: Int64): Promise<Array<InviteResponse>> {
		return this.json<Array<InviteResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/invites`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/invites`
	 */
	membersInvite(teamId: Int64, body: InviteRequest): Promise<IssuedResponse> {
		return this.json<IssuedResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/invites`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/invites/{invite_id}`
	 */
	membersRevokeInvite(teamId: Int64, inviteId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/invites/${encodeURIComponent(String(inviteId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/invites/{invite_id}/resend`
	 */
	membersResendInvite(teamId: Int64, inviteId: Int64): Promise<IssuedResponse> {
		return this.json<IssuedResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/invites/${encodeURIComponent(String(inviteId))}/resend`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/logs/search`
	 */
	logSearchSearch(teamId: Int64, body: Query): Promise<LogSearchSearchResponse> {
		return this.json<LogSearchSearchResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/logs/search`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/logs/settings`
	 */
	logSearchGetSettings(teamId: Int64): Promise<LogSearchSettingsResponse> {
		return this.json<LogSearchSettingsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/logs/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/logs/settings`
	 */
	logSearchPutSettings(teamId: Int64, body: LogSearchSettingsInput): Promise<LogSearchSettingsResponse> {
		return this.json<LogSearchSettingsResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/logs/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/logs/sources`
	 */
	logSearchListSources(teamId: Int64): Promise<Array<SourceResponse>> {
		return this.json<Array<SourceResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/logs/sources`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/members`
	 */
	membersList(teamId: Int64): Promise<Array<MembersMemberResponse>> {
		return this.json<Array<MembersMemberResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/members`
	 */
	membersAdd(teamId: Int64, body: AddMemberRequest): Promise<AddedMemberResponse> {
		return this.json<AddedMemberResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/members/{user_id}`
	 */
	membersRemove(teamId: Int64, userId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members/${encodeURIComponent(String(userId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/members/{user_id}`
	 */
	membersUpdateRole(teamId: Int64, userId: Int64, body: UpdateRoleRequest): Promise<void> {
		return this.empty("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members/${encodeURIComponent(String(userId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/members/{user_id}/api-tokens`
	 */
	membersListMemberTokens(teamId: Int64, userId: Int64): Promise<Array<TokenResponse>> {
		return this.json<Array<TokenResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members/${encodeURIComponent(String(userId))}/api-tokens`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/members/{user_id}/api-tokens/{token_id}`
	 */
	membersRevokeMemberToken(teamId: Int64, userId: Int64, tokenId: Int64): Promise<MembersRevokedResponse> {
		return this.json<MembersRevokedResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members/${encodeURIComponent(String(userId))}/api-tokens/${encodeURIComponent(String(tokenId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/members/{user_id}/unlock`
	 */
	membersUnlock(teamId: Int64, userId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/members/${encodeURIComponent(String(userId))}/unlock`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/model-files`
	 */
	modelFilesList(teamId: Int64): Promise<Array<ModelFileResponse>> {
		return this.json<Array<ModelFileResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/model-files`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/model-files`
	 */
	modelFilesCreate(teamId: Int64, body: ModelFilesCreateRequest): Promise<ModelFileResponse> {
		return this.json<ModelFileResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/model-files`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/model-files/{model_file_id}`
	 */
	modelFilesRemove(teamId: Int64, modelFileId: Int64): Promise<ModelFilesDeleteResponse> {
		return this.json<ModelFilesDeleteResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/model-files/${encodeURIComponent(String(modelFileId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/model-files/{model_file_id}`
	 */
	modelFilesShow(teamId: Int64, modelFileId: Int64): Promise<ModelFileResponse> {
		return this.json<ModelFileResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/model-files/${encodeURIComponent(String(modelFileId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/model-files/{model_file_id}/cancel`
	 */
	modelFilesCancel(teamId: Int64, modelFileId: Int64): Promise<ModelFileResponse> {
		return this.json<ModelFileResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/model-files/${encodeURIComponent(String(modelFileId))}/cancel`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/model-files/{model_file_id}/retry`
	 */
	modelFilesRetry(teamId: Int64, modelFileId: Int64): Promise<ModelFileResponse> {
		return this.json<ModelFileResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/model-files/${encodeURIComponent(String(modelFileId))}/retry`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/networks/of/{kind}/{resource_id}`
	 */
	networksOfResource(teamId: Int64, kind: string, resourceId: Int64): Promise<OfResponse> {
		return this.json<OfResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/networks/of/${encodeURIComponent(String(kind))}/${encodeURIComponent(String(resourceId))}`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/networks/{network_id}`
	 */
	networksRemove(teamId: Int64, networkId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/networks/${encodeURIComponent(String(networkId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/networks/{network_id}`
	 */
	networksShow(teamId: Int64, networkId: Int64): Promise<ViewResponse> {
		return this.json<ViewResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/networks/${encodeURIComponent(String(networkId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/networks/{network_id}`
	 */
	networksRename(teamId: Int64, networkId: Int64, body: RenameRequest): Promise<NetworkResponse> {
		return this.json<NetworkResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/networks/${encodeURIComponent(String(networkId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/networks/{network_id}/members`
	 */
	networksAttach(teamId: Int64, networkId: Int64, body: NetworksAttachRequest): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/networks/${encodeURIComponent(String(networkId))}/members`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/networks/{network_id}/members/{kind}/{resource_id}`
	 */
	networksDetach(teamId: Int64, networkId: Int64, kind: string, resourceId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/networks/${encodeURIComponent(String(networkId))}/members/${encodeURIComponent(String(kind))}/${encodeURIComponent(String(resourceId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/alerts`
	 */
	notificationsListAlerts(teamId: Int64): Promise<Array<AlertResponse>> {
		return this.json<Array<AlertResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/alerts`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/alerts`
	 */
	notificationsCreateAlert(teamId: Int64, body: AlertRequest): Promise<IdAnswer> {
		return this.json<IdAnswer>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/alerts`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/notifications/alerts/{alert_id}`
	 */
	notificationsRemoveAlert(teamId: Int64, alertId: Int64): Promise<IdAnswer> {
		return this.json<IdAnswer>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/alerts/${encodeURIComponent(String(alertId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/notifications/alerts/{alert_id}`
	 */
	notificationsUpdateAlert(teamId: Int64, alertId: Int64, body: AlertEnabledRequest): Promise<IdAnswer> {
		return this.json<IdAnswer>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/alerts/${encodeURIComponent(String(alertId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/channels`
	 */
	notificationsListChannels(teamId: Int64): Promise<Array<ChannelResponse>> {
		return this.json<Array<ChannelResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/channels`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/channels`
	 */
	notificationsCreateChannel(teamId: Int64, body: CreateChannelRequest): Promise<ChannelResponse> {
		return this.json<ChannelResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/channels`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/notifications/channels/{channel_id}`
	 */
	notificationsRemoveChannel(teamId: Int64, channelId: Int64): Promise<IdAnswer> {
		return this.json<IdAnswer>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/channels/${encodeURIComponent(String(channelId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/notifications/channels/{channel_id}`
	 */
	notificationsUpdateChannel(teamId: Int64, channelId: Int64, body: UpdateChannelRequest): Promise<ChannelResponse> {
		return this.json<ChannelResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/channels/${encodeURIComponent(String(channelId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/channels/{channel_id}/test`
	 */
	notificationsTestChannel(teamId: Int64, channelId: Int64): Promise<NotificationsTestResponse> {
		return this.json<NotificationsTestResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/channels/${encodeURIComponent(String(channelId))}/test`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/deliveries`
	 */
	notificationsListDeliveries(teamId: Int64): Promise<DeliveriesResponse> {
		return this.json<DeliveriesResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/deliveries`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/deliveries/{delivery_id}/retry`
	 */
	notificationsRetryDelivery(teamId: Int64, deliveryId: Int64): Promise<IdAnswer> {
		return this.json<IdAnswer>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/deliveries/${encodeURIComponent(String(deliveryId))}/retry`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/events`
	 */
	notificationsEventKinds(teamId: Int64): Promise<Array<EventKindResponse>> {
		return this.json<Array<EventKindResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/events`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/feed`
	 */
	notificationsFeed(teamId: Int64): Promise<FeedResponse> {
		return this.json<FeedResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/feed`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/feed/read-all`
	 */
	notificationsReadAll(teamId: Int64): Promise<UnreadAnswer> {
		return this.json<UnreadAnswer>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/feed/read-all`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/feed/{event_id}/read`
	 */
	notificationsReadOne(teamId: Int64, eventId: Int64): Promise<IdAnswer> {
		return this.json<IdAnswer>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/feed/${encodeURIComponent(String(eventId))}/read`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/rules`
	 */
	notificationsListRules(teamId: Int64): Promise<Array<RuleResponse>> {
		return this.json<Array<RuleResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/rules`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/notifications/rules`
	 */
	notificationsCreateRule(teamId: Int64, body: RuleRequest): Promise<IdAnswer> {
		return this.json<IdAnswer>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/rules`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/notifications/rules/{rule_id}`
	 */
	notificationsRemoveRule(teamId: Int64, ruleId: Int64): Promise<IdAnswer> {
		return this.json<IdAnswer>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/rules/${encodeURIComponent(String(ruleId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/notifications/rules/{rule_id}`
	 */
	notificationsUpdateRule(teamId: Int64, ruleId: Int64, body: RuleRequest): Promise<IdAnswer> {
		return this.json<IdAnswer>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/rules/${encodeURIComponent(String(ruleId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/settings`
	 */
	notificationsGetSettings(teamId: Int64): Promise<NotificationsSettingsBody> {
		return this.json<NotificationsSettingsBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/notifications/settings`
	 */
	notificationsPutSettings(teamId: Int64, body: NotificationsSettingsBody): Promise<NotificationsSettingsBody> {
		return this.json<NotificationsSettingsBody>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/notifications/smtp`
	 */
	notificationsDeleteSmtp(teamId: Int64): Promise<SavedAnswer> {
		return this.json<SavedAnswer>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/smtp`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/notifications/smtp`
	 */
	notificationsGetSmtp(teamId: Int64): Promise<SmtpResponse | null> {
		return this.json<SmtpResponse | null>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/smtp`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/notifications/smtp`
	 */
	notificationsPutSmtp(teamId: Int64, body: SmtpRequest): Promise<SavedAnswer> {
		return this.json<SavedAnswer>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/notifications/smtp`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/policies`
	 */
	policiesView(teamId: Int64): Promise<PoliciesView> {
		return this.json<PoliciesView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/policies`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/policies/exceptions`
	 */
	policiesRevoke(teamId: Int64, body: PoliciesExceptionInput): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/policies/exceptions`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/policies/exceptions`
	 */
	policiesGrant(teamId: Int64, body: PoliciesExceptionInput): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/policies/exceptions`, { body, contentType: "application/json" });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/policies/rules/{rule}`
	 */
	policiesSetTeam(teamId: Int64, rule: string, body: PolicySettingInput): Promise<void> {
		return this.empty("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/policies/rules/${encodeURIComponent(String(rule))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/presets`
	 */
	presetsList(teamId: Int64): Promise<Array<PresetsPreset>> {
		return this.json<Array<PresetsPreset>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/presets`
	 */
	presetsImport(teamId: Int64, body: Import): Promise<PresetsPreset> {
		return this.json<PresetsPreset>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/presets/apply`
	 */
	presetsApply(teamId: Int64, body: PresetsRequest): Promise<PresetsApplied> {
		return this.json<PresetsApplied>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/apply`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/presets/catalog`
	 */
	presetsCatalog(teamId: Int64): Promise<Array<CatalogPreset>> {
		return this.json<Array<CatalogPreset>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/catalog`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/presets/catalog/{id}`
	 */
	presetsCatalogPreset(teamId: Int64, id: string): Promise<CatalogPreset> {
		return this.json<CatalogPreset>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/catalog/${encodeURIComponent(String(id))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/presets/from-project/{project_id}`
	 */
	presetsFromProject(teamId: Int64, projectId: Int64): Promise<PresetFile> {
		return this.json<PresetFile>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/from-project/${encodeURIComponent(String(projectId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/presets/from-project/{project_id}`
	 */
	presetsSaveProject(teamId: Int64, projectId: Int64, body: NewPreset): Promise<PresetsPreset> {
		return this.json<PresetsPreset>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/from-project/${encodeURIComponent(String(projectId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/presets/needs`
	 */
	presetsNeeds(teamId: Int64, body: PresetFileBody): Promise<Asked> {
		return this.json<Asked>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/needs`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/presets/plan`
	 */
	presetsPlan(teamId: Int64, body: PresetsRequest): Promise<IacPlan> {
		return this.json<IacPlan>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/plan`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/presets/{preset_id}`
	 */
	presetsRemove(teamId: Int64, presetId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/${encodeURIComponent(String(presetId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/presets/{preset_id}`
	 */
	presetsOne(teamId: Int64, presetId: Int64): Promise<PresetsPreset> {
		return this.json<PresetsPreset>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/presets/${encodeURIComponent(String(presetId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects`
	 */
	projectsList(teamId: Int64): Promise<Array<ProjectResponse>> {
		return this.json<Array<ProjectResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects`
	 */
	projectsCreate(teamId: Int64, body: CreateProjectRequest): Promise<ProjectResponse> {
		return this.json<ProjectResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}`
	 */
	projectsRemove(teamId: Int64, projectId: Int64): Promise<DeleteProjectResponse> {
		return this.json<DeleteProjectResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications`
	 */
	applicationsList(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<ApplicationResponse>> {
		return this.json<Array<ApplicationResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications`
	 */
	applicationsCreate(teamId: Int64, projectId: Int64, body: CreateApplicationRequest): Promise<ApplicationResponse> {
		return this.json<ApplicationResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}`
	 */
	applicationsRemove(teamId: Int64, projectId: Int64, applicationId: Int64, query: { confirm?: string; force?: boolean } = {}): Promise<DeleteApplicationResponse> {
		return this.json<DeleteApplicationResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}`, { query });
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}`
	 */
	applicationsUpdate(teamId: Int64, projectId: Int64, applicationId: Int64, body: UpdateApplicationRequest): Promise<ApplicationResponse> {
		return this.json<ApplicationResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/auto-update`
	 */
	autoUpdateShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<AutoUpdateResponse> {
		return this.json<AutoUpdateResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/auto-update`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/auto-update`
	 */
	autoUpdateUpdate(teamId: Int64, projectId: Int64, applicationId: Int64, body: AutoUpdateUpdateRequest): Promise<AutoUpdateResponse> {
		return this.json<AutoUpdateResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/auto-update`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/auto-update/check`
	 */
	autoUpdateCheck(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<AutoUpdateResponse> {
		return this.json<AutoUpdateResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/auto-update/check`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/canary`
	 */
	canaryShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<CanaryView> {
		return this.json<CanaryView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/canary`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/canary`
	 */
	canarySet(teamId: Int64, projectId: Int64, applicationId: Int64, body: CanaryUpdate): Promise<CanaryView> {
		return this.json<CanaryView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/canary`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deploy-diff`
	 */
	deploymentsDeployDiff(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<DeployDiff> {
		return this.json<DeployDiff>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deploy-diff`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deployments`
	 */
	deploymentsList(teamId: Int64, projectId: Int64, applicationId: Int64, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<DeploymentResponse>> {
		return this.json<Array<DeploymentResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deployments`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deployments`
	 */
	deploymentsCreate(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deployments`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deployments/{deployment_id}`
	 */
	deploymentsGetOne(teamId: Int64, projectId: Int64, applicationId: Int64, deploymentId: Int64): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deployments/${encodeURIComponent(String(deploymentId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deployments/{deployment_id}/build-logs`
	 */
	deploymentsBuildLogs(teamId: Int64, projectId: Int64, applicationId: Int64, deploymentId: Int64): AsyncGenerator<ServerEvent<LogLine>> {
		return this.events<LogLine>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deployments/${encodeURIComponent(String(deploymentId))}/build-logs`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deployments/{deployment_id}/cancel`
	 */
	deploymentsCancel(teamId: Int64, projectId: Int64, applicationId: Int64, deploymentId: Int64): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deployments/${encodeURIComponent(String(deploymentId))}/cancel`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/deployments/{deployment_id}/rollback`
	 */
	deploymentsRollback(teamId: Int64, projectId: Int64, applicationId: Int64, deploymentId: Int64): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/deployments/${encodeURIComponent(String(deploymentId))}/rollback`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/domains`
	 */
	domainsList(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<Array<DomainResponse>> {
		return this.json<Array<DomainResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/domains`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/domains`
	 */
	domainsCreate(teamId: Int64, projectId: Int64, applicationId: Int64, body: CreateDomainRequest): Promise<DomainResponse> {
		return this.json<DomainResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/domains`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/domains/{domain_id}`
	 */
	domainsRemove(teamId: Int64, projectId: Int64, applicationId: Int64, domainId: Int64): Promise<DeleteDomainResponse> {
		return this.json<DeleteDomainResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/domains/${encodeURIComponent(String(domainId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/edge`
	 */
	edgeShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<EdgeView> {
		return this.json<EdgeView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/edge`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/edge`
	 */
	edgeSet(teamId: Int64, projectId: Int64, applicationId: Int64, body: EdgeRequest): Promise<EdgeView> {
		return this.json<EdgeView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/edge`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/env-vars`
	 */
	envVarsList(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<Array<EnvVarResponse>> {
		return this.json<Array<EnvVarResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/env-vars`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/env-vars`
	 */
	envVarsUpsert(teamId: Int64, projectId: Int64, applicationId: Int64, body: UpsertEnvVarRequest): Promise<EnvVarResponse> {
		return this.json<EnvVarResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/env-vars`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/env-vars/bulk`
	 */
	envVarsBulk(teamId: Int64, projectId: Int64, applicationId: Int64, body: BulkEnvVarRequest): Promise<BulkEnvVarResponse> {
		return this.json<BulkEnvVarResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/env-vars/bulk`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/env-vars/resolved`
	 */
	envVarsResolved(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<ResolvedEnvResponse> {
		return this.json<ResolvedEnvResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/env-vars/resolved`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/env-vars/{env_var_id}`
	 */
	envVarsRemove(teamId: Int64, projectId: Int64, applicationId: Int64, envVarId: Int64): Promise<DeleteEnvVarResponse> {
		return this.json<DeleteEnvVarResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/env-vars/${encodeURIComponent(String(envVarId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/failover`
	 */
	failoverShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<FailoverView> {
		return this.json<FailoverView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/failover`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/failover`
	 */
	failoverSet(teamId: Int64, projectId: Int64, applicationId: Int64, body: FailoverRequest): Promise<FailoverView> {
		return this.json<FailoverView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/failover`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/logs`
	 */
	applicationsLogs(teamId: Int64, projectId: Int64, applicationId: Int64, query: { follow?: boolean; tail?: number } = {}): AsyncGenerator<ServerEvent<ContainerLogLine>> {
		return this.events<ContainerLogLine>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/logs`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/mcp`
	 */
	mcpServersAppLinks(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<Array<McpServersLinkResponse>> {
		return this.json<Array<McpServersLinkResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/mcp`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/mcp`
	 */
	mcpServersLink(teamId: Int64, projectId: Int64, applicationId: Int64, body: McpServersLinkRequest): Promise<McpServersLinkResponse> {
		return this.json<McpServersLinkResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/mcp`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/mcp/{mcp_id}`
	 */
	mcpServersUnlink(teamId: Int64, projectId: Int64, applicationId: Int64, mcpId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/mcp/${encodeURIComponent(String(mcpId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/metrics`
	 */
	metricsApplication(teamId: Int64, projectId: Int64, applicationId: Int64, query: { range?: string | null } = {}): Promise<Array<ResourcePoint>> {
		return this.json<Array<ResourcePoint>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/metrics`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/metrics/extra`
	 */
	metricsApplicationExtra(teamId: Int64, projectId: Int64, applicationId: Int64, query: { range?: string | null } = {}): Promise<Extras> {
		return this.json<Extras>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/metrics/extra`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/models`
	 */
	linksList(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<Array<LinksLinkResponse>> {
		return this.json<Array<LinksLinkResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/models`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/models`
	 */
	linksLink(teamId: Int64, projectId: Int64, applicationId: Int64, body: LinksLinkRequest): Promise<LinksLinkResponse> {
		return this.json<LinksLinkResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/models`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/models/{model_id}`
	 */
	linksUnlink(teamId: Int64, projectId: Int64, applicationId: Int64, modelId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/models/${encodeURIComponent(String(modelId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/models/{model_id}/default`
	 */
	linksSetDefault(teamId: Int64, projectId: Int64, applicationId: Int64, modelId: Int64): Promise<LinksLinkResponse> {
		return this.json<LinksLinkResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/models/${encodeURIComponent(String(modelId))}/default`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/move`
	 */
	movesPlan(teamId: Int64, projectId: Int64, applicationId: Int64, query: { backup_target_id?: Int64 | null } = {}): Promise<MovePlanResponse> {
		return this.json<MovePlanResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/move`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/move`
	 */
	movesStart(teamId: Int64, projectId: Int64, applicationId: Int64, body: MoveRequest): Promise<MoveResponse> {
		return this.json<MoveResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/move`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/moves`
	 */
	movesHistory(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<Array<MoveResponse>> {
		return this.json<Array<MoveResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/moves`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/predeploy`
	 */
	predeployShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<PredeploySettings> {
		return this.json<PredeploySettings>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/predeploy`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/predeploy`
	 */
	predeploySet(teamId: Int64, projectId: Int64, applicationId: Int64, body: PredeployUpdate): Promise<PredeploySettings> {
		return this.json<PredeploySettings>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/predeploy`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/promote`
	 */
	applicationsPromotionPlan(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<PromotionPlanResponse> {
		return this.json<PromotionPlanResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/promote`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/promote`
	 */
	applicationsPromote(teamId: Int64, projectId: Int64, applicationId: Int64, body: PromoteRequest): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/promote`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/quadlet`
	 */
	quadletApplication(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<ViewBody> {
		return this.json<ViewBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/quadlet`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/requests`
	 */
	requestLogSearch(teamId: Int64, projectId: Int64, applicationId: Int64, query: { limit?: number | null; method?: string | null; min_ms?: number | null; path?: string | null; q?: string | null; since?: Int64 | null; status?: string | null; until?: Int64 | null } = {}): Promise<RequestLogSearchResponse> {
		return this.json<RequestLogSearchResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/requests`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/requests/settings`
	 */
	requestLogGetSettings(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<RequestLogSettingsResponse> {
		return this.json<RequestLogSettingsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/requests/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/requests/settings`
	 */
	requestLogPutSettings(teamId: Int64, projectId: Int64, applicationId: Int64, body: RequestLogSettingsInput): Promise<RequestLogSettingsResponse> {
		return this.json<RequestLogSettingsResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/requests/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/restart`
	 */
	applicationsRestart(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/restart`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/secrets`
	 */
	secretProvidersStatus(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<SecretProvidersDriftStatus> {
		return this.json<SecretProvidersDriftStatus>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/secrets`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/secrets`
	 */
	secretProvidersSetRedeploy(teamId: Int64, projectId: Int64, applicationId: Int64, body: Redeploy): Promise<SecretProvidersDriftStatus> {
		return this.json<SecretProvidersDriftStatus>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/secrets`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/secrets/check`
	 */
	secretProvidersCheck(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<SecretProvidersDriftStatus> {
		return this.json<SecretProvidersDriftStatus>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/secrets/check`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/sleep`
	 */
	sleepShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<SleepView> {
		return this.json<SleepView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/sleep`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/sleep`
	 */
	sleepSet(teamId: Int64, projectId: Int64, applicationId: Int64, body: SleepUpdate): Promise<SleepView> {
		return this.json<SleepView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/sleep`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/stop`
	 */
	applicationsStop(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/stop`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/tailscale`
	 */
	tailscaleDisable(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<ShowResponse> {
		return this.json<ShowResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/tailscale`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/tailscale`
	 */
	tailscaleShow(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<ShowResponse> {
		return this.json<ShowResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/tailscale`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/tailscale`
	 */
	tailscaleEnable(teamId: Int64, projectId: Int64, applicationId: Int64, body?: EnableRequest): Promise<ExposureResponse> {
		return this.json<ExposureResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/tailscale`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/uploads`
	 */
	uploadsCreate(teamId: Int64, projectId: Int64, applicationId: Int64, body: BodyInit): Promise<DeploymentResponse> {
		return this.json<DeploymentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/uploads`, { body, contentType: "application/octet-stream" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes`
	 */
	volumesList(teamId: Int64, projectId: Int64, applicationId: Int64): Promise<Array<AppVolume>> {
		return this.json<Array<AppVolume>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes`
	 */
	volumesCreate(teamId: Int64, projectId: Int64, applicationId: Int64, body: CreateVolumeRequest): Promise<AppVolume> {
		return this.json<AppVolume>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}`
	 */
	volumesDetach(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64): Promise<DeleteVolumeResponse> {
		return this.json<DeleteVolumeResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}`
	 */
	volumesAttach(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64, body: VolumesAttachRequest): Promise<AppVolume> {
		return this.json<AppVolume>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}/backups`
	 */
	volumeBackupsListAtApplications(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<VolumeBackupsBackupResponse>> {
		return this.json<Array<VolumeBackupsBackupResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}/backups`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}/backups`
	 */
	volumeBackupsCreateAtApplications(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64): Promise<VolumeBackupsBackupResponse> {
		return this.json<VolumeBackupsBackupResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}/backups`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}/backups/settings`
	 */
	volumeBackupsSettingsAtApplications(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64): Promise<VolumeBackupsSettingsResponse> {
		return this.json<VolumeBackupsSettingsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}/backups/settings`
	 */
	volumeBackupsSaveSettingsAtApplications(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64, body: VolumeBackupsSettingsBody): Promise<VolumeBackupsSettingsResponse> {
		return this.json<VolumeBackupsSettingsResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}/backups/{backup_id}`
	 */
	volumeBackupsRemoveAtApplications(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64, backupId: Int64): Promise<VolumeBackupsDeleteResponse> {
		return this.json<VolumeBackupsDeleteResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/${encodeURIComponent(String(backupId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/applications/{application_id}/volumes/{volume_id}/backups/{backup_id}/restore`
	 */
	volumeBackupsRestoreAtApplications(teamId: Int64, projectId: Int64, applicationId: Int64, volumeId: Int64, backupId: Int64, body: RestoreBody): Promise<VolumeBackupsRestoreResponse> {
		return this.json<VolumeBackupsRestoreResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/applications/${encodeURIComponent(String(applicationId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/${encodeURIComponent(String(backupId))}/restore`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/apply`
	 */
	iacApply(teamId: Int64, projectId: Int64, body: BodyInit, query: { deploy?: boolean | null; prune?: boolean | null } = {}): Promise<IacApplied> {
		return this.json<IacApplied>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/apply`, { body, contentType: "application/toml", query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/buckets`
	 */
	bucketsList(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<Bucket>> {
		return this.json<Array<Bucket>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/buckets`
	 */
	bucketsCreate(teamId: Int64, projectId: Int64, body: NewBucket): Promise<Bucket> {
		return this.json<Bucket>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}`
	 */
	bucketsRemove(teamId: Int64, projectId: Int64, bucketId: Int64, body?: Removal): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}`
	 */
	bucketsOne(teamId: Int64, projectId: Int64, bucketId: Int64): Promise<BucketsDetail> {
		return this.json<BucketsDetail>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/backup-target`
	 */
	bucketsBackupTarget(teamId: Int64, projectId: Int64, bucketId: Int64, body: NewTarget): Promise<Created> {
		return this.json<Created>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/backup-target`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/credentials`
	 */
	bucketsCredentials(teamId: Int64, projectId: Int64, bucketId: Int64): Promise<Record<string, string>> {
		return this.json<Record<string, string>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/credentials`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/objects`
	 */
	bucketsDeleteObject(teamId: Int64, projectId: Int64, bucketId: Int64, query: { key: string }): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/objects`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/objects`
	 */
	bucketsObjects(teamId: Int64, projectId: Int64, bucketId: Int64, query: { after?: string | null; prefix?: string } = {}): Promise<BucketsConsolePage> {
		return this.json<BucketsConsolePage>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/objects`, { query });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/objects`
	 */
	bucketsUpload(teamId: Int64, projectId: Int64, bucketId: Int64, body: BodyInit, query: { key: string }): Promise<void> {
		return this.empty("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/objects`, { body, contentType: "application/octet-stream", query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/objects/content`
	 */
	bucketsDownload(teamId: Int64, projectId: Int64, bucketId: Int64, query: { key: string }): Promise<Response> {
		return this.send("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/objects/content`, { query });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/public`
	 */
	bucketsExpose(teamId: Int64, projectId: Int64, bucketId: Int64, body: Exposure): Promise<void> {
		return this.empty("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/public`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/restart`
	 */
	bucketsRestart(teamId: Int64, projectId: Int64, bucketId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/restart`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/rotate`
	 */
	bucketsRotate(teamId: Int64, projectId: Int64, bucketId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/rotate`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}/stop`
	 */
	bucketsStop(teamId: Int64, projectId: Int64, bucketId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/buckets/${encodeURIComponent(String(bucketId))}/stop`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/bundle-export`
	 */
	bundleExportBundle(teamId: Int64, projectId: Int64, body: ExportBody): Promise<Response> {
		return this.send("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/bundle-export`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/cron`
	 */
	cronList(teamId: Int64, projectId: Int64, query: { application_id?: Int64 | null; environment_id?: Int64 | null } = {}): Promise<Array<TaskResponse>> {
		return this.json<Array<TaskResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/cron`
	 */
	cronCreate(teamId: Int64, projectId: Int64, body: CronCreateRequest): Promise<TaskResponse> {
		return this.json<TaskResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/cron/preview`
	 */
	cronPreview(teamId: Int64, projectId: Int64, query: { schedule: string; timezone?: string }): Promise<PreviewResponse> {
		return this.json<PreviewResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/preview`, { query });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}`
	 */
	cronRemove(teamId: Int64, projectId: Int64, taskId: Int64): Promise<Deleted> {
		return this.json<Deleted>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}`
	 */
	cronShow(teamId: Int64, projectId: Int64, taskId: Int64): Promise<TaskResponse> {
		return this.json<TaskResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}`
	 */
	cronUpdate(teamId: Int64, projectId: Int64, taskId: Int64, body: CronUpdateRequest): Promise<TaskResponse> {
		return this.json<TaskResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}/pause`
	 */
	cronPause(teamId: Int64, projectId: Int64, taskId: Int64): Promise<TaskResponse> {
		return this.json<TaskResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}/pause`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}/resume`
	 */
	cronResume(teamId: Int64, projectId: Int64, taskId: Int64): Promise<TaskResponse> {
		return this.json<TaskResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}/resume`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}/run`
	 */
	cronRunNow(teamId: Int64, projectId: Int64, taskId: Int64): Promise<RunResponse> {
		return this.json<RunResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}/run`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}/runs`
	 */
	cronListRuns(teamId: Int64, projectId: Int64, taskId: Int64, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<RunResponse>> {
		return this.json<Array<RunResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}/runs`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}/runs/{run_id}`
	 */
	cronShowRun(teamId: Int64, projectId: Int64, taskId: Int64, runId: Int64): Promise<RunResponse> {
		return this.json<RunResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}/runs/${encodeURIComponent(String(runId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/cron/{task_id}/runs/{run_id}/cancel`
	 */
	cronCancel(teamId: Int64, projectId: Int64, taskId: Int64, runId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/cron/${encodeURIComponent(String(taskId))}/runs/${encodeURIComponent(String(runId))}/cancel`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases`
	 */
	databasesList(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<DatabaseResponse>> {
		return this.json<Array<DatabaseResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases`
	 */
	databasesCreate(teamId: Int64, projectId: Int64, body: CreateDatabaseRequest): Promise<DatabaseResponse> {
		return this.json<DatabaseResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}`
	 */
	databasesRemove(teamId: Int64, projectId: Int64, databaseId: Int64, query: { confirm?: string; force?: boolean; purge_data?: boolean } = {}): Promise<LeftBehind | DatabaseResponse> {
		return this.json<LeftBehind | DatabaseResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}`
	 */
	databasesGetOne(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<DatabaseResponse> {
		return this.json<DatabaseResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/backups`
	 */
	backupsList(teamId: Int64, projectId: Int64, databaseId: Int64, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<BackupsBackupResponse>> {
		return this.json<Array<BackupsBackupResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/backups`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/backups`
	 */
	backupsCreate(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<BackupsBackupResponse> {
		return this.json<BackupsBackupResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/backups`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/backups/{backup_id}`
	 */
	backupsRemove(teamId: Int64, projectId: Int64, databaseId: Int64, backupId: Int64): Promise<DeleteBackupResponse> {
		return this.json<DeleteBackupResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/backups/${encodeURIComponent(String(backupId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/backups/{backup_id}/restore`
	 */
	backupsRestore(teamId: Int64, projectId: Int64, databaseId: Int64, backupId: Int64): Promise<BackupsBackupResponse> {
		return this.json<BackupsBackupResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/backups/${encodeURIComponent(String(backupId))}/restore`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/data/query`
	 */
	databasesDataQuery(teamId: Int64, projectId: Int64, databaseId: Int64, body: QueryBody): Promise<DataResult> {
		return this.json<DataResult>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/data/query`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/data/rows`
	 */
	databasesDataRows(teamId: Int64, projectId: Int64, databaseId: Int64, query: { after?: string | null; before?: string | null; column?: string | null; offset?: Int64 | null; schema: string; table: string; value?: string | null }): Promise<RowsResponse> {
		return this.json<RowsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/data/rows`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/data/rows`
	 */
	databasesDataChange(teamId: Int64, projectId: Int64, databaseId: Int64, body: DatabasesDataChange): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/data/rows`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/data/tables`
	 */
	databasesDataTables(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<Array<TableInfo>> {
		return this.json<Array<TableInfo>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/data/tables`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/drills`
	 */
	backupsDrillsList(teamId: Int64, projectId: Int64, databaseId: Int64, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<DrillResponse>> {
		return this.json<Array<DrillResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/drills`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/drills`
	 */
	backupsDrillsRunNow(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<DrillResponse> {
		return this.json<DrillResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/drills`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/drills/schedule`
	 */
	backupsDrillsSchedule(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<ScheduleResponse> {
		return this.json<ScheduleResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/drills/schedule`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/drills/schedule`
	 */
	backupsDrillsSetSchedule(teamId: Int64, projectId: Int64, databaseId: Int64, body: ScheduleBody): Promise<ScheduleResponse> {
		return this.json<ScheduleResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/drills/schedule`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/logs`
	 */
	databasesLogs(teamId: Int64, projectId: Int64, databaseId: Int64, query: { follow?: boolean; tail?: number } = {}): AsyncGenerator<ServerEvent<ContainerLogLine>> {
		return this.events<ContainerLogLine>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/logs`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/metrics`
	 */
	metricsDatabase(teamId: Int64, projectId: Int64, databaseId: Int64, query: { range?: string | null } = {}): Promise<Array<ResourcePoint>> {
		return this.json<Array<ResourcePoint>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/metrics`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/metrics/extra`
	 */
	metricsDatabaseExtra(teamId: Int64, projectId: Int64, databaseId: Int64, query: { range?: string | null } = {}): Promise<Extras> {
		return this.json<Extras>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/metrics/extra`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/pitr`
	 */
	backupsPitrOverview(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<OverviewResponse> {
		return this.json<OverviewResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/pitr`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/pitr/restore`
	 */
	backupsPitrRestore(teamId: Int64, projectId: Int64, databaseId: Int64, body: RestoreRequest): Promise<BackupsPitrRestoreResponse> {
		return this.json<BackupsPitrRestoreResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/pitr/restore`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/pooler`
	 */
	databasesDisablePooler(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/pooler`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/pooler`
	 */
	databasesConfigurePooler(teamId: Int64, projectId: Int64, databaseId: Int64, body: PoolerInput): Promise<PoolerView> {
		return this.json<PoolerView>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/pooler`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/quadlet`
	 */
	quadletDatabase(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<ViewBody> {
		return this.json<ViewBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/quadlet`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/restart`
	 */
	databasesRestart(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<DatabaseResponse> {
		return this.json<DatabaseResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/restart`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/settings`
	 */
	databasesUpdateSettings(teamId: Int64, projectId: Int64, databaseId: Int64, body: DatabasesSettingsRequest): Promise<DatabaseResponse> {
		return this.json<DatabaseResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/start`
	 */
	databasesStart(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<DatabaseResponse> {
		return this.json<DatabaseResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/start`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/stop`
	 */
	databasesStop(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<DatabaseResponse> {
		return this.json<DatabaseResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/stop`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/upgrade`
	 */
	databasesUpgradeStatus(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<UpgradeStatus> {
		return this.json<UpgradeStatus>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/upgrade`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/upgrade`
	 */
	databasesStartUpgrade(teamId: Int64, projectId: Int64, databaseId: Int64, body: UpgradeRequest): Promise<UpgradeView> {
		return this.json<UpgradeView>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/upgrade`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/upgrade/kept-copy`
	 */
	databasesDeleteKept(teamId: Int64, projectId: Int64, databaseId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/upgrade/kept-copy`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/upgrade/preflight`
	 */
	databasesPreflight(teamId: Int64, projectId: Int64, databaseId: Int64, body: VersionRequest): Promise<DatabasesUpgradeReport> {
		return this.json<DatabasesUpgradeReport>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/upgrade/preflight`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/databases/{database_id}/upgrade/rollback`
	 */
	databasesRollBack(teamId: Int64, projectId: Int64, databaseId: Int64, body: RollBackRequest): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/databases/${encodeURIComponent(String(databaseId))}/upgrade/rollback`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/environments`
	 */
	environmentsList(teamId: Int64, projectId: Int64): Promise<Array<EnvironmentResponse>> {
		return this.json<Array<EnvironmentResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/environments`
	 */
	environmentsCreate(teamId: Int64, projectId: Int64, body: EnvironmentsCreateRequest): Promise<EnvironmentResponse> {
		return this.json<EnvironmentResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/environments/clones/{clone_id}`
	 */
	environmentsCloneShow(teamId: Int64, projectId: Int64, cloneId: Int64): Promise<CloneResponse> {
		return this.json<CloneResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/clones/${encodeURIComponent(String(cloneId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/environments/order`
	 */
	environmentsReorder(teamId: Int64, projectId: Int64, body: OrderRequest): Promise<Array<EnvironmentResponse>> {
		return this.json<Array<EnvironmentResponse>>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/order`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}`
	 */
	environmentsRemove(teamId: Int64, projectId: Int64, environmentId: Int64): Promise<EnvironmentsDeleteResponse> {
		return this.json<EnvironmentsDeleteResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}`
	 */
	environmentsShow(teamId: Int64, projectId: Int64, environmentId: Int64): Promise<EnvironmentResponse> {
		return this.json<EnvironmentResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}`
	 */
	environmentsUpdate(teamId: Int64, projectId: Int64, environmentId: Int64, body: EnvironmentsUpdateRequest): Promise<EnvironmentResponse> {
		return this.json<EnvironmentResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}/clone`
	 */
	environmentsCloneStart(teamId: Int64, projectId: Int64, environmentId: Int64, body: CloneRequest): Promise<CloneResponse> {
		return this.json<CloneResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}/clone`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}/clone/preview`
	 */
	environmentsClonePreview(teamId: Int64, projectId: Int64, environmentId: Int64, body: CloneRequest): Promise<EnvironmentsClonePlan> {
		return this.json<EnvironmentsClonePlan>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}/clone/preview`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}/servers`
	 */
	placementShowPool(teamId: Int64, projectId: Int64, environmentId: Int64): Promise<Array<PoolServer>> {
		return this.json<Array<PoolServer>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}/servers`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/environments/{environment_id}/servers`
	 */
	placementSetPool(teamId: Int64, projectId: Int64, environmentId: Int64, body: PoolRequest): Promise<Array<PoolServer>> {
		return this.json<Array<PoolServer>>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/environments/${encodeURIComponent(String(environmentId))}/servers`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/export`
	 */
	iacExport(teamId: Int64, projectId: Int64): Promise<Response> {
		return this.send("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/export`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/external-resources`
	 */
	externalResourcesList(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<ExternalResourcesSummary>> {
		return this.json<Array<ExternalResourcesSummary>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/external-resources`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/external-resources`
	 */
	externalResourcesCreate(teamId: Int64, projectId: Int64, body: NewExternal): Promise<ExternalResourcesSummary> {
		return this.json<ExternalResourcesSummary>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/external-resources`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/external-resources/{external_id}`
	 */
	externalResourcesRemove(teamId: Int64, projectId: Int64, externalId: Int64): Promise<DeleteExternalResponse> {
		return this.json<DeleteExternalResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/external-resources/${encodeURIComponent(String(externalId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/external-resources/{external_id}`
	 */
	externalResourcesOne(teamId: Int64, projectId: Int64, externalId: Int64): Promise<ExternalResourcesDetail> {
		return this.json<ExternalResourcesDetail>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/external-resources/${encodeURIComponent(String(externalId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/projects/{project_id}/external-resources/{external_id}`
	 */
	externalResourcesUpdate(teamId: Int64, projectId: Int64, externalId: Int64, body: ExternalResourcesChange): Promise<ExternalResourcesDetail> {
		return this.json<ExternalResourcesDetail>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/external-resources/${encodeURIComponent(String(externalId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers`
	 */
	mcpServersList(teamId: Int64, projectId: Int64): Promise<Array<ListedResponse>> {
		return this.json<Array<ListedResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers`
	 */
	mcpServersCreate(teamId: Int64, projectId: Int64, body: McpServersCreateRequest): Promise<CreateResponse> {
		return this.json<CreateResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers/{id}`
	 */
	mcpServersShow(teamId: Int64, projectId: Int64, id: Int64, query: { reveal?: boolean } = {}): Promise<McpServersServerResponse> {
		return this.json<McpServersServerResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers/${encodeURIComponent(String(id))}`, { query });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers/{id}`
	 */
	mcpServersUpdate(teamId: Int64, projectId: Int64, id: Int64, body: McpServersUpdateRequest): Promise<McpServersServerResponse> {
		return this.json<McpServersServerResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers/${encodeURIComponent(String(id))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers/{id}/links`
	 */
	mcpServersServerLinks(teamId: Int64, projectId: Int64, id: Int64): Promise<Array<LinkedAppResponse>> {
		return this.json<Array<LinkedAppResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers/${encodeURIComponent(String(id))}/links`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers/{id}/tools`
	 */
	mcpServersTools(teamId: Int64, projectId: Int64, id: Int64): Promise<Tools> {
		return this.json<Tools>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers/${encodeURIComponent(String(id))}/tools`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/mcp-servers/{id}/usage`
	 */
	mcpServersUsage(teamId: Int64, projectId: Int64, id: Int64): Promise<Array<McpServersUsageResponse>> {
		return this.json<Array<McpServersUsageResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/mcp-servers/${encodeURIComponent(String(id))}/usage`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models`
	 */
	modelsList(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<ModelResponse>> {
		return this.json<Array<ModelResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/models`
	 */
	modelsCreate(teamId: Int64, projectId: Int64, body: ModelsCreateRequest): Promise<ModelResponse> {
		return this.json<ModelResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models/engines`
	 */
	modelsEnginesCatalog(teamId: Int64, projectId: Int64): Promise<Array<EngineInfo>> {
		return this.json<Array<EngineInfo>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/engines`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}`
	 */
	modelsRemove(teamId: Int64, projectId: Int64, modelId: Int64): Promise<ModelResponse> {
		return this.json<ModelResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}`
	 */
	modelsShow(teamId: Int64, projectId: Int64, modelId: Int64): Promise<ModelResponse> {
		return this.json<ModelResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/logs`
	 */
	modelsLogs(teamId: Int64, projectId: Int64, modelId: Int64, query: { follow?: boolean; tail?: number } = {}): AsyncGenerator<ServerEvent<ContainerLogLine>> {
		return this.events<ContainerLogLine>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/logs`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/metrics`
	 */
	metricsModel(teamId: Int64, projectId: Int64, modelId: Int64, query: { range?: string | null } = {}): Promise<Array<ResourcePoint>> {
		return this.json<Array<ResourcePoint>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/metrics`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/metrics/extra`
	 */
	metricsModelExtra(teamId: Int64, projectId: Int64, modelId: Int64, query: { range?: string | null } = {}): Promise<Extras> {
		return this.json<Extras>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/metrics/extra`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/quadlet`
	 */
	quadletModel(teamId: Int64, projectId: Int64, modelId: Int64): Promise<ViewBody> {
		return this.json<ViewBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/quadlet`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/restart`
	 */
	modelsRestart(teamId: Int64, projectId: Int64, modelId: Int64): Promise<ModelResponse> {
		return this.json<ModelResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/restart`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/start`
	 */
	modelsStart(teamId: Int64, projectId: Int64, modelId: Int64): Promise<ModelResponse> {
		return this.json<ModelResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/start`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/models/{model_id}/stop`
	 */
	modelsStop(teamId: Int64, projectId: Int64, modelId: Int64): Promise<ModelResponse> {
		return this.json<ModelResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/models/${encodeURIComponent(String(modelId))}/stop`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/plan`
	 */
	iacPlan(teamId: Int64, projectId: Int64, body: BodyInit, query: { deploy?: boolean | null; prune?: boolean | null } = {}): Promise<IacPlan> {
		return this.json<IacPlan>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/plan`, { body, contentType: "application/toml", query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/quadlet/export`
	 */
	quadletExportProject(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null; secrets?: boolean } = {}): Promise<Response> {
		return this.send("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/quadlet/export`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks`
	 */
	stacksList(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<StackResponse>> {
		return this.json<Array<StackResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/stacks`
	 */
	stacksCreate(teamId: Int64, projectId: Int64, body: CreateStackRequest): Promise<StackResponse> {
		return this.json<StackResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}`
	 */
	stacksRemove(teamId: Int64, projectId: Int64, stackId: Int64, query: { confirm?: string; force?: boolean; purge_volumes?: boolean } = {}): Promise<LeftBehind | StackResponse> {
		return this.json<LeftBehind | StackResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}`
	 */
	stacksGetOne(teamId: Int64, projectId: Int64, stackId: Int64): Promise<StackResponse> {
		return this.json<StackResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}`
	 */
	stacksUpdate(teamId: Int64, projectId: Int64, stackId: Int64, body: UpdateStackRequest): Promise<StackResponse> {
		return this.json<StackResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/deploy`
	 */
	stacksDeploy(teamId: Int64, projectId: Int64, stackId: Int64): Promise<StackResponse> {
		return this.json<StackResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/deploy`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/metrics`
	 */
	metricsStack(teamId: Int64, projectId: Int64, stackId: Int64, query: { range?: string | null } = {}): Promise<Array<ResourcePoint>> {
		return this.json<Array<ResourcePoint>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/metrics`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/metrics/extra`
	 */
	metricsStackExtra(teamId: Int64, projectId: Int64, stackId: Int64, query: { range?: string | null } = {}): Promise<Extras> {
		return this.json<Extras>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/metrics/extra`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/quadlet`
	 */
	quadletStack(teamId: Int64, projectId: Int64, stackId: Int64): Promise<ViewBody> {
		return this.json<ViewBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/quadlet`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/services/{service}/domain`
	 */
	stacksClearDomain(teamId: Int64, projectId: Int64, stackId: Int64, service: string): Promise<ServiceResponse> {
		return this.json<ServiceResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/services/${encodeURIComponent(String(service))}/domain`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/services/{service}/domain`
	 */
	stacksSetDomain(teamId: Int64, projectId: Int64, stackId: Int64, service: string, body: DomainRequest): Promise<ServiceResponse> {
		return this.json<ServiceResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/services/${encodeURIComponent(String(service))}/domain`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/services/{service}/logs`
	 */
	stacksLogs(teamId: Int64, projectId: Int64, stackId: Int64, service: string, query: { follow?: boolean; tail?: number } = {}): AsyncGenerator<ServerEvent<ContainerLogLine>> {
		return this.events<ContainerLogLine>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/services/${encodeURIComponent(String(service))}/logs`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/services/{service}/restart`
	 */
	stacksRestartService(teamId: Int64, projectId: Int64, stackId: Int64, service: string): Promise<Restarted> {
		return this.json<Restarted>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/services/${encodeURIComponent(String(service))}/restart`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/stop`
	 */
	stacksStop(teamId: Int64, projectId: Int64, stackId: Int64): Promise<StackResponse> {
		return this.json<StackResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/stop`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups`
	 */
	volumeBackupsListAtStacks(teamId: Int64, projectId: Int64, stackId: Int64, volumeKey: string, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<VolumeBackupsBackupResponse>> {
		return this.json<Array<VolumeBackupsBackupResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/volumes/${encodeURIComponent(String(volumeKey))}/backups`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups`
	 */
	volumeBackupsCreateAtStacks(teamId: Int64, projectId: Int64, stackId: Int64, volumeKey: string): Promise<VolumeBackupsBackupResponse> {
		return this.json<VolumeBackupsBackupResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/volumes/${encodeURIComponent(String(volumeKey))}/backups`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups/settings`
	 */
	volumeBackupsSettingsAtStacks(teamId: Int64, projectId: Int64, stackId: Int64, volumeKey: string): Promise<VolumeBackupsSettingsResponse> {
		return this.json<VolumeBackupsSettingsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/volumes/${encodeURIComponent(String(volumeKey))}/backups/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups/settings`
	 */
	volumeBackupsSaveSettingsAtStacks(teamId: Int64, projectId: Int64, stackId: Int64, volumeKey: string, body: VolumeBackupsSettingsBody): Promise<VolumeBackupsSettingsResponse> {
		return this.json<VolumeBackupsSettingsResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/volumes/${encodeURIComponent(String(volumeKey))}/backups/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups/{backup_id}`
	 */
	volumeBackupsRemoveAtStacks(teamId: Int64, projectId: Int64, stackId: Int64, volumeKey: string, backupId: Int64): Promise<VolumeBackupsDeleteResponse> {
		return this.json<VolumeBackupsDeleteResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/volumes/${encodeURIComponent(String(volumeKey))}/backups/${encodeURIComponent(String(backupId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/stacks/{stack_id}/volumes/{volume_key}/backups/{backup_id}/restore`
	 */
	volumeBackupsRestoreAtStacks(teamId: Int64, projectId: Int64, stackId: Int64, volumeKey: string, backupId: Int64, body: RestoreBody): Promise<VolumeBackupsRestoreResponse> {
		return this.json<VolumeBackupsRestoreResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/stacks/${encodeURIComponent(String(stackId))}/volumes/${encodeURIComponent(String(volumeKey))}/backups/${encodeURIComponent(String(backupId))}/restore`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/templates/import`
	 */
	templatesImport(teamId: Int64, projectId: Int64, body: TemplatesImportRequest): Promise<Deployed> {
		return this.json<Deployed>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/templates/import`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/templates/import/preview`
	 */
	templatesImportPreview(teamId: Int64, projectId: Int64, body: ImportFiles): Promise<ImportPreview> {
		return this.json<ImportPreview>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/templates/import/preview`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/templates/{template_id}/deploy`
	 */
	templatesDeploy(teamId: Int64, projectId: Int64, templateId: string, body: DeployRequest): Promise<Deployed> {
		return this.json<Deployed>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/templates/${encodeURIComponent(String(templateId))}/deploy`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/volumes`
	 */
	volumesListVolumes(teamId: Int64, projectId: Int64, query: { environment_id?: Int64 | null } = {}): Promise<Array<VolumesSummary>> {
		return this.json<Array<VolumesSummary>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/volumes`
	 */
	volumesCreateVolume(teamId: Int64, projectId: Int64, body: NewVolumeRequest): Promise<Volume> {
		return this.json<Volume>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}`
	 */
	volumesRemoveVolume(teamId: Int64, projectId: Int64, volumeId: Int64): Promise<DeleteVolumeResponse> {
		return this.json<DeleteVolumeResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}`
	 */
	volumesGetVolume(teamId: Int64, projectId: Int64, volumeId: Int64): Promise<VolumesDetail> {
		return this.json<VolumesDetail>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}`
	 */
	volumesUpdateVolume(teamId: Int64, projectId: Int64, volumeId: Int64, body: VolumesChange): Promise<VolumesDetail> {
		return this.json<VolumesDetail>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups`
	 */
	volumeBackupsList(teamId: Int64, projectId: Int64, volumeId: Int64, query: { before?: Int64 | null; limit?: Int64 | null } = {}): Promise<Array<VolumeBackupsBackupResponse>> {
		return this.json<Array<VolumeBackupsBackupResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}/backups`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups`
	 */
	volumeBackupsCreate(teamId: Int64, projectId: Int64, volumeId: Int64): Promise<VolumeBackupsBackupResponse> {
		return this.json<VolumeBackupsBackupResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}/backups`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups/settings`
	 */
	volumeBackupsSettings(teamId: Int64, projectId: Int64, volumeId: Int64): Promise<VolumeBackupsSettingsResponse> {
		return this.json<VolumeBackupsSettingsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups/settings`
	 */
	volumeBackupsSaveSettings(teamId: Int64, projectId: Int64, volumeId: Int64, body: VolumeBackupsSettingsBody): Promise<VolumeBackupsSettingsResponse> {
		return this.json<VolumeBackupsSettingsResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups/{backup_id}`
	 */
	volumeBackupsRemove(teamId: Int64, projectId: Int64, volumeId: Int64, backupId: Int64): Promise<VolumeBackupsDeleteResponse> {
		return this.json<VolumeBackupsDeleteResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/${encodeURIComponent(String(backupId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/projects/{project_id}/volumes/{volume_id}/backups/{backup_id}/restore`
	 */
	volumeBackupsRestore(teamId: Int64, projectId: Int64, volumeId: Int64, backupId: Int64, body: RestoreBody): Promise<VolumeBackupsRestoreResponse> {
		return this.json<VolumeBackupsRestoreResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/projects/${encodeURIComponent(String(projectId))}/volumes/${encodeURIComponent(String(volumeId))}/backups/${encodeURIComponent(String(backupId))}/restore`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/quadlet/export`
	 */
	quadletExportTeam(teamId: Int64, query: { environment_id?: Int64 | null; secrets?: boolean } = {}): Promise<Response> {
		return this.send("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/quadlet/export`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/registries`
	 */
	registriesList(teamId: Int64): Promise<Array<RegistryResponse>> {
		return this.json<Array<RegistryResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/registries`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/registries`
	 */
	registriesCreate(teamId: Int64, body: CreateRegistryRequest): Promise<RegistryResponse> {
		return this.json<RegistryResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/registries`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/registries/test`
	 */
	registriesTestNew(teamId: Int64, body: CreateRegistryRequest): Promise<RegistriesLoginResponse> {
		return this.json<RegistriesLoginResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/registries/test`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/registries/{registry_id}`
	 */
	registriesRemove(teamId: Int64, registryId: Int64): Promise<DeleteRegistryResponse> {
		return this.json<DeleteRegistryResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/registries/${encodeURIComponent(String(registryId))}`);
	}

	/**
	 * `PATCH /api/v1/teams/{team_id}/registries/{registry_id}`
	 */
	registriesUpdate(teamId: Int64, registryId: Int64, body: UpdateRegistryRequest): Promise<RegistryResponse> {
		return this.json<RegistryResponse>("PATCH", `/api/v1/teams/${encodeURIComponent(String(teamId))}/registries/${encodeURIComponent(String(registryId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/registries/{registry_id}/test`
	 */
	registriesTest(teamId: Int64, registryId: Int64, body?: TestRequest): Promise<RegistriesLoginResponse> {
		return this.json<RegistriesLoginResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/registries/${encodeURIComponent(String(registryId))}/test`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/roles`
	 */
	membersListRoles(teamId: Int64): Promise<Array<RoleResponse>> {
		return this.json<Array<RoleResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/roles`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/roles`
	 */
	membersCreateRole(teamId: Int64, body: RoleInput): Promise<RoleResponse> {
		return this.json<RoleResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/roles`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/roles/{role_id}`
	 */
	membersDeleteRole(teamId: Int64, roleId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/roles/${encodeURIComponent(String(roleId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/roles/{role_id}`
	 */
	membersEditRole(teamId: Int64, roleId: Int64, body: RoleInput): Promise<RoleResponse> {
		return this.json<RoleResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/roles/${encodeURIComponent(String(roleId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes`
	 */
	sandboxesList(teamId: Int64): Promise<Array<Sandbox>> {
		return this.json<Array<Sandbox>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/sandboxes`
	 */
	sandboxesCreate(teamId: Int64, body: NewSandbox): Promise<Sandbox> {
		return this.json<Sandbox>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/runtimes`
	 */
	sandboxesRuntimes(teamId: Int64): Promise<Runtimes> {
		return this.json<Runtimes>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/runtimes`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/sandboxes/runtimes`
	 */
	sandboxesPutRuntimes(teamId: Int64, body: Runtimes): Promise<Runtimes> {
		return this.json<Runtimes>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/runtimes`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/templates`
	 */
	sandboxesTemplates(teamId: Int64): Promise<Array<Template>> {
		return this.json<Array<Template>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/templates`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/sandboxes/{sandbox_id}`
	 */
	sandboxesRemove(teamId: Int64, sandboxId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/{sandbox_id}`
	 */
	sandboxesOne(teamId: Int64, sandboxId: Int64): Promise<Sandbox> {
		return this.json<Sandbox>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/exec`
	 */
	sandboxesExec(teamId: Int64, sandboxId: Int64, body: Command): Promise<SandboxExecResult> {
		return this.json<SandboxExecResult>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/exec`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/exec/stream`
	 */
	sandboxesStreamOpen(teamId: Int64, sandboxId: Int64): string {
		return this.socket(`/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/exec/stream`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/extend`
	 */
	sandboxesExtend(teamId: Int64, sandboxId: Int64, body: Extend): Promise<Sandbox> {
		return this.json<Sandbox>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/extend`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/file`
	 */
	sandboxesRead(teamId: Int64, sandboxId: Int64, query: { path: string }): Promise<Response> {
		return this.send("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/file`, { query });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/file`
	 */
	sandboxesWrite(teamId: Int64, sandboxId: Int64, body: BodyInit, query: { path: string }): Promise<void> {
		return this.empty("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/file`, { body, contentType: "application/octet-stream", query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/files`
	 */
	sandboxesFiles(teamId: Int64, sandboxId: Int64, query: { path: string }): Promise<SandboxFiles> {
		return this.json<SandboxFiles>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/files`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/kill`
	 */
	sandboxesKill(teamId: Int64, sandboxId: Int64): Promise<Sandbox> {
		return this.json<Sandbox>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/kill`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/network`
	 */
	sandboxesNetwork(teamId: Int64, sandboxId: Int64): Promise<SandboxesNetwork> {
		return this.json<SandboxesNetwork>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/network`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/sandboxes/{sandbox_id}/network`
	 */
	sandboxesPutNetwork(teamId: Int64, sandboxId: Int64, body: SandboxAllow): Promise<Sandbox> {
		return this.json<Sandbox>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/sandboxes/${encodeURIComponent(String(sandboxId))}/network`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/secret-providers`
	 */
	secretProvidersList(teamId: Int64): Promise<Array<SecretProvidersView>> {
		return this.json<Array<SecretProvidersView>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/secret-providers`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/secret-providers`
	 */
	secretProvidersCreate(teamId: Int64, body: SecretProvidersBody): Promise<SecretProvidersOutcome> {
		return this.json<SecretProvidersOutcome>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/secret-providers`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/secret-providers/names/{name}`
	 */
	secretProvidersNames(teamId: Int64, name: string, query: { dir?: string } = {}): Promise<Array<string>> {
		return this.json<Array<string>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/secret-providers/names/${encodeURIComponent(String(name))}`, { query });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/secret-providers/{id}`
	 */
	secretProvidersRemove(teamId: Int64, id: Int64): Promise<null> {
		return this.json<null>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/secret-providers/${encodeURIComponent(String(id))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/secret-providers/{id}`
	 */
	secretProvidersUpdate(teamId: Int64, id: Int64, body: SecretProvidersBody): Promise<SecretProvidersOutcome> {
		return this.json<SecretProvidersOutcome>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/secret-providers/${encodeURIComponent(String(id))}`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/secret-providers/{id}/test`
	 */
	secretProvidersTest(teamId: Int64, id: Int64, body?: SecretProvidersTestBody): Promise<SecretProvidersOutcome> {
		return this.json<SecretProvidersOutcome>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/secret-providers/${encodeURIComponent(String(id))}/test`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/security`
	 */
	scanningOverview(teamId: Int64): Promise<Array<OverviewRow>> {
		return this.json<Array<OverviewRow>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/security/ignores`
	 */
	scanningIgnores(teamId: Int64): Promise<Array<IgnoreView>> {
		return this.json<Array<IgnoreView>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/ignores`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/security/ignores`
	 */
	scanningAddIgnore(teamId: Int64, body: IgnoreBody): Promise<ScanningIgnored> {
		return this.json<ScanningIgnored>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/ignores`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/security/ignores/{ignore_id}`
	 */
	scanningRemoveIgnore(teamId: Int64, ignoreId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/ignores/${encodeURIComponent(String(ignoreId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/security/projects/{project_id}/{kind}/{id}`
	 */
	scanningSubject(teamId: Int64, projectId: Int64, kind: string, id: Int64): Promise<SubjectView> {
		return this.json<SubjectView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/projects/${encodeURIComponent(String(projectId))}/${encodeURIComponent(String(kind))}/${encodeURIComponent(String(id))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/security/projects/{project_id}/{kind}/{id}/scan`
	 */
	scanningScanAgain(teamId: Int64, projectId: Int64, kind: string, id: Int64): Promise<Queued> {
		return this.json<Queued>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/projects/${encodeURIComponent(String(projectId))}/${encodeURIComponent(String(kind))}/${encodeURIComponent(String(id))}/scan`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/security/scans/{scan_id}`
	 */
	scanningScan(teamId: Int64, scanId: Int64, query: { act_now?: boolean; fixable?: boolean; ignored?: boolean; severity?: string | null } = {}): Promise<ScanFindings> {
		return this.json<ScanFindings>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/scans/${encodeURIComponent(String(scanId))}`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/security/scans/{scan_id}/sbom`
	 */
	scanningSbom(teamId: Int64, scanId: Int64): Promise<Response> {
		return this.send("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/scans/${encodeURIComponent(String(scanId))}/sbom`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/security/servers/{server_id}`
	 */
	scanningGetSettings(teamId: Int64, serverId: Int64): Promise<ScanSettingsView> {
		return this.json<ScanSettingsView>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/servers/${encodeURIComponent(String(serverId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/security/servers/{server_id}`
	 */
	scanningPutSettings(teamId: Int64, serverId: Int64, body: ScanningSettingsBody): Promise<void> {
		return this.empty("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/security/servers/${encodeURIComponent(String(serverId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers`
	 */
	serversList(teamId: Int64): Promise<Array<ServersServerResponse>> {
		return this.json<Array<ServersServerResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers`
	 */
	serversCreate(teamId: Int64, body: CreateServerRequest): Promise<ServersServerResponse> {
		return this.json<ServersServerResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/lent`
	 */
	placementLent(teamId: Int64): Promise<Array<Lent>> {
		return this.json<Array<Lent>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/lent`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/servers/{server_id}`
	 */
	serversRemove(teamId: Int64, serverId: Int64): Promise<DeleteServerResponse> {
		return this.json<DeleteServerResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/servers/{server_id}/address`
	 */
	serversSetAddress(teamId: Int64, serverId: Int64, body: AddressRequest): Promise<ServersServerResponse> {
		return this.json<ServersServerResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/address`, { body, contentType: "application/json" });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/servers/{server_id}/availability`
	 */
	serversSetAvailability(teamId: Int64, serverId: Int64, body: AvailabilityRequest): Promise<ServersServerResponse> {
		return this.json<ServersServerResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/availability`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/bootstrap`
	 */
	serversBootstrap(teamId: Int64, serverId: Int64, query: { reset_host_key?: boolean } = {}): Promise<ServersServerResponse> {
		return this.json<ServersServerResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/bootstrap`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/drain`
	 */
	movesDrainPlan(teamId: Int64, serverId: Int64, query: { backup_target_id?: Int64 | null; target_server_id?: Int64 | null } = {}): Promise<DrainPlanResponse> {
		return this.json<DrainPlanResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/drain`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/drain`
	 */
	movesDrain(teamId: Int64, serverId: Int64, body: DrainRequest): Promise<DrainResponse> {
		return this.json<DrainResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/drain`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/grants`
	 */
	placementListGrants(teamId: Int64, serverId: Int64): Promise<Array<PlacementGrantsGrant>> {
		return this.json<Array<PlacementGrantsGrant>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/grants`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/grants`
	 */
	placementGrant(teamId: Int64, serverId: Int64, body: GrantRequest): Promise<Array<PlacementGrantsGrant>> {
		return this.json<Array<PlacementGrantsGrant>>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/grants`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/servers/{server_id}/grants/{team_id}`
	 */
	placementRevoke(teamId: Int64, serverId: Int64, teamId2: Int64): Promise<Revoked | null> {
		return this.json<Revoked | null>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/grants/${encodeURIComponent(String(teamId2))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/host/containers`
	 */
	serversListAtHostContainers(teamId: Int64, serverId: Int64): Promise<ServersHostListing> {
		return this.json<ServersHostListing>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers`);
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/servers/{server_id}/host/containers/{container}`
	 */
	serversRemoveAtHostContainers(teamId: Int64, serverId: Int64, container: string): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers/${encodeURIComponent(String(container))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/host/containers/{container}`
	 */
	serversInspect(teamId: Int64, serverId: Int64, container: string, query: { reveal?: boolean } = {}): Promise<HostInspect> {
		return this.json<HostInspect>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers/${encodeURIComponent(String(container))}`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/host/containers/{container}/logs`
	 */
	serversLogs(teamId: Int64, serverId: Int64, container: string, query: { follow?: boolean; tail?: number } = {}): AsyncGenerator<ServerEvent<ContainerLogLine>> {
		return this.events<ContainerLogLine>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers/${encodeURIComponent(String(container))}/logs`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/host/containers/{container}/restart`
	 */
	serversRestart(teamId: Int64, serverId: Int64, container: string): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers/${encodeURIComponent(String(container))}/restart`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/host/containers/{container}/start`
	 */
	serversStart(teamId: Int64, serverId: Int64, container: string): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers/${encodeURIComponent(String(container))}/start`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/host/containers/{container}/stop`
	 */
	serversStop(teamId: Int64, serverId: Int64, container: string): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/containers/${encodeURIComponent(String(container))}/stop`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/host/prune`
	 */
	serversPrune(teamId: Int64, serverId: Int64, body: PruneBody): Promise<Pruned> {
		return this.json<Pruned>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/prune`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/host/reclaimable`
	 */
	serversReclaimable(teamId: Int64, serverId: Int64): Promise<Reclaimable> {
		return this.json<Reclaimable>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/host/reclaimable`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/metrics`
	 */
	metricsServer(teamId: Int64, serverId: Int64, query: { range?: string | null } = {}): Promise<Array<ServerPoint>> {
		return this.json<Array<ServerPoint>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/metrics`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/networks`
	 */
	networksList(teamId: Int64, serverId: Int64): Promise<Array<ViewResponse>> {
		return this.json<Array<ViewResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/networks`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/networks`
	 */
	networksCreate(teamId: Int64, serverId: Int64, body: NetworksCreateRequest): Promise<NetworkResponse> {
		return this.json<NetworkResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/networks`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/networks/import`
	 */
	networksImport(teamId: Int64, serverId: Int64, body: NetworksImportRequest): Promise<NetworkResponse> {
		return this.json<NetworkResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/networks/import`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/networks/migrate`
	 */
	networksMigrateServer(teamId: Int64, serverId: Int64): Promise<MigrateResponse> {
		return this.json<MigrateResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/networks/migrate`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/networks/scan`
	 */
	networksScan(teamId: Int64, serverId: Int64): Promise<Array<Importable>> {
		return this.json<Array<Importable>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/networks/scan`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/servers/{server_id}/proxy`
	 */
	serversSetProxy(teamId: Int64, serverId: Int64, body: ProxyRequest): Promise<ProxyResponse> {
		return this.json<ProxyResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/proxy`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/servers/{server_id}/tunnel`
	 */
	cloudflareDisable(teamId: Int64, serverId: Int64, query: { confirm?: string; force?: boolean } = {}): Promise<TunnelResponse> {
		return this.json<TunnelResponse>("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/tunnel`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/servers/{server_id}/tunnel`
	 */
	cloudflareShow(teamId: Int64, serverId: Int64): Promise<TunnelResponse> {
		return this.json<TunnelResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/tunnel`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/servers/{server_id}/tunnel`
	 */
	cloudflareEnable(teamId: Int64, serverId: Int64, body: EnableBody): Promise<TunnelResponse> {
		return this.json<TunnelResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/tunnel`, { body, contentType: "application/json" });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/servers/{server_id}/undrain`
	 */
	movesUndrain(teamId: Int64, serverId: Int64): Promise<UndrainResponse> {
		return this.json<UndrainResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/servers/${encodeURIComponent(String(serverId))}/undrain`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/ssh-keys`
	 */
	sshKeysList(teamId: Int64): Promise<Array<KeyResponse>> {
		return this.json<Array<KeyResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/ssh-keys`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/ssh-keys`
	 */
	sshKeysCreate(teamId: Int64, body: CreateKeyRequest): Promise<KeyResponse> {
		return this.json<KeyResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/ssh-keys`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/ssh-keys/{key_id}`
	 */
	sshKeysRemove(teamId: Int64, keyId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/ssh-keys/${encodeURIComponent(String(keyId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/ssh-keys/{key_id}`
	 */
	sshKeysShow(teamId: Int64, keyId: Int64): Promise<KeyResponse> {
		return this.json<KeyResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/ssh-keys/${encodeURIComponent(String(keyId))}`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/ssh-keys/{key_id}/rotate`
	 */
	sshKeysRotate(teamId: Int64, keyId: Int64): Promise<RotationResponse> {
		return this.json<RotationResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/ssh-keys/${encodeURIComponent(String(keyId))}/rotate`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/tailscale`
	 */
	tailscaleGetSettings(teamId: Int64): Promise<TailscaleSettingsResponse> {
		return this.json<TailscaleSettingsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/tailscale`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/tailscale`
	 */
	tailscalePutSettings(teamId: Int64, body: TailscaleSettingsRequest): Promise<TailscaleSettingsResponse> {
		return this.json<TailscaleSettingsResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/tailscale`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/terminal/recording`
	 */
	terminalGetRecording(teamId: Int64): Promise<Recording> {
		return this.json<Recording>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/terminal/recording`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/terminal/recording`
	 */
	terminalPutRecording(teamId: Int64, body: Recording): Promise<Recording> {
		return this.json<Recording>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/terminal/recording`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/terminal/sessions`
	 */
	terminalListSessions(teamId: Int64): Promise<Array<SessionResponse>> {
		return this.json<Array<SessionResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/terminal/sessions`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/terminal/sessions/{id}/transcript`
	 */
	terminalGetTranscript(teamId: Int64, id: Int64): Promise<string> {
		return this.text("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/terminal/sessions/${encodeURIComponent(String(id))}/transcript`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/uptime/checks`
	 */
	uptimeList(teamId: Int64): Promise<Array<CheckResponse>> {
		return this.json<Array<CheckResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks`);
	}

	/**
	 * `POST /api/v1/teams/{team_id}/uptime/checks`
	 */
	uptimeCreate(teamId: Int64, body: CheckInput): Promise<CheckResponse> {
		return this.json<CheckResponse>("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks`, { body, contentType: "application/json" });
	}

	/**
	 * `DELETE /api/v1/teams/{team_id}/uptime/checks/{check_id}`
	 */
	uptimeRemove(teamId: Int64, checkId: Int64): Promise<void> {
		return this.empty("DELETE", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks/${encodeURIComponent(String(checkId))}`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/uptime/checks/{check_id}`
	 */
	uptimeShow(teamId: Int64, checkId: Int64): Promise<CheckResponse> {
		return this.json<CheckResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks/${encodeURIComponent(String(checkId))}`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/uptime/checks/{check_id}`
	 */
	uptimeUpdate(teamId: Int64, checkId: Int64, body: CheckInput): Promise<CheckResponse> {
		return this.json<CheckResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks/${encodeURIComponent(String(checkId))}`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/uptime/checks/{check_id}/incidents`
	 */
	uptimeIncidents(teamId: Int64, checkId: Int64): Promise<Array<IncidentResponse>> {
		return this.json<Array<IncidentResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks/${encodeURIComponent(String(checkId))}/incidents`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/uptime/checks/{check_id}/results`
	 */
	uptimeResults(teamId: Int64, checkId: Int64, query: { range?: string | null } = {}): Promise<ResultsResponse> {
		return this.json<ResultsResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks/${encodeURIComponent(String(checkId))}/results`, { query });
	}

	/**
	 * `POST /api/v1/teams/{team_id}/uptime/checks/{check_id}/run`
	 */
	uptimeRun(teamId: Int64, checkId: Int64): Promise<void> {
		return this.empty("POST", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/checks/${encodeURIComponent(String(checkId))}/run`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/uptime/settings`
	 */
	uptimeGetSettings(teamId: Int64): Promise<UptimeSettingsBody> {
		return this.json<UptimeSettingsBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/settings`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/uptime/settings`
	 */
	uptimePutSettings(teamId: Int64, body: UptimeSettingsBody): Promise<UptimeSettingsBody> {
		return this.json<UptimeSettingsBody>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/settings`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/uptime/status-page`
	 */
	uptimeGetStatusPage(teamId: Int64): Promise<StatusPageBody> {
		return this.json<StatusPageBody>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/status-page`);
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/uptime/status-page`
	 */
	uptimePutStatusPage(teamId: Int64, body: StatusPageBodyInput): Promise<StatusPageBody> {
		return this.json<StatusPageBody>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/uptime/status-page`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/usage`
	 */
	quotasUsage(teamId: Int64): Promise<QuotasUsageResponse> {
		return this.json<QuotasUsageResponse>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/usage`);
	}

	/**
	 * `GET /api/v1/teams/{team_id}/usage/export`
	 */
	quotasExport(teamId: Int64, query: { days?: Int64 | null; grain?: string | null } = {}): Promise<Response> {
		return this.send("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/usage/export`, { query });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/usage/history`
	 */
	quotasHistory(teamId: Int64, query: { days?: Int64 | null; grain?: string | null } = {}): Promise<Array<BucketResponse>> {
		return this.json<Array<BucketResponse>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/usage/history`, { query });
	}

	/**
	 * `PUT /api/v1/teams/{team_id}/usage/limits`
	 */
	quotasSetLimits(teamId: Int64, body: LimitsBody): Promise<QuotasUsageResponse> {
		return this.json<QuotasUsageResponse>("PUT", `/api/v1/teams/${encodeURIComponent(String(teamId))}/usage/limits`, { body, contentType: "application/json" });
	}

	/**
	 * `GET /api/v1/teams/{team_id}/volume-sources`
	 */
	volumeSourcesOffers(teamId: Int64): Promise<Array<Offer>> {
		return this.json<Array<Offer>>("GET", `/api/v1/teams/${encodeURIComponent(String(teamId))}/volume-sources`);
	}

	/**
	 * `GET /api/v1/templates`
	 */
	templatesList(query: { category?: string | null; q?: string | null } = {}): Promise<TemplatesListResponse> {
		return this.json<TemplatesListResponse>("GET", `/api/v1/templates`, { query });
	}

	/**
	 * `POST /api/v1/templates/refresh`
	 */
	templatesRefresh(): Promise<Refreshed> {
		return this.json<Refreshed>("POST", `/api/v1/templates/refresh`);
	}

	/**
	 * `GET /api/v1/templates/{template_id}`
	 */
	templatesDetail(templateId: string): Promise<TemplatesDetail> {
		return this.json<TemplatesDetail>("GET", `/api/v1/templates/${encodeURIComponent(String(templateId))}`);
	}

	/**
	 * `POST /api/v1/webhooks/deploy/{application_id}`
	 */
	webhooksDeploy(applicationId: Int64, body: BodyInit): Promise<WebhooksIgnored | WebhookAnswer> {
		return this.json<WebhooksIgnored | WebhookAnswer>("POST", `/api/v1/webhooks/deploy/${encodeURIComponent(String(applicationId))}`, { body, contentType: "application/octet-stream" });
	}

	/**
	 * `GET /avatars/team/{team_id}`
	 */
	avatarsServeTeam(teamId: Int64): Promise<Response> {
		return this.send("GET", `/avatars/team/${encodeURIComponent(String(teamId))}`);
	}

	/**
	 * `GET /avatars/user/{user_id}`
	 */
	avatarsServeUser(userId: Int64): Promise<Response> {
		return this.send("GET", `/avatars/user/${encodeURIComponent(String(userId))}`);
	}

	/**
	 * `POST /git-providers/github/webhook/{provider_id}`
	 */
	gitProvidersGithub(providerId: Int64, body: BodyInit): Promise<GithubAnswer> {
		return this.json<GithubAnswer>("POST", `/git-providers/github/webhook/${encodeURIComponent(String(providerId))}`, { body, contentType: "application/octet-stream" });
	}

	/**
	 * `GET /health`
	 */
	health(): Promise<string> {
		return this.text("GET", `/health`);
	}

	/**
	 * `DELETE /mcp`
	 */
	mcpNotAllowed(): Promise<void> {
		return this.empty("DELETE", `/mcp`);
	}

	/**
	 * `GET /mcp`
	 */
	mcpNotAllowedAtMcp(): Promise<void> {
		return this.empty("GET", `/mcp`);
	}

	/**
	 * `POST /mcp`
	 */
	mcpHandle(body: BodyInit): Promise<unknown> {
		return this.json<unknown>("POST", `/mcp`, { body, contentType: "application/octet-stream" });
	}

	/**
	 * `GET /static/logos/{file}`
	 */
	logosServe(file: string): Promise<Response> {
		return this.send("GET", `/static/logos/${encodeURIComponent(String(file))}`);
	}

	/**
	 * `POST /webhooks/deploy/{application_id}`
	 */
	webhooksDeployAtWebhooksDeploy(applicationId: Int64, body: BodyInit): Promise<WebhooksIgnored | WebhookAnswer> {
		return this.json<WebhooksIgnored | WebhookAnswer>("POST", `/webhooks/deploy/${encodeURIComponent(String(applicationId))}`, { body, contentType: "application/octet-stream" });
	}

	/**
	 * `GET /ws/terminal/{resource}`
	 */
	terminalOpen(resource: string, query: { cols?: number | null; exec?: boolean; project?: Int64 | null; rows?: number | null; team?: Int64 | null } = {}): string {
		return this.socket(`/ws/terminal/${encodeURIComponent(String(resource))}`, query);
	}
}
