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
