// Run by the Rust test `openapi::tests::the_typescript_client_lists_and_deploys` against a test
// instance. Node strips the types (22.18 or newer); there is nothing to install.
import assert from "node:assert/strict";

import { ApiError, Podkit, parseJson, stringifyJson } from "./client.ts";

const baseUrl = process.env.PODKIT_URL!;
const podkit = new Podkit({ baseUrl, token: process.env.PODKIT_TOKEN! });

const applications = await podkit.applicationsList(1, 1);
const application = applications.find((a) => a.slug === "api") ?? applications[0];
assert.ok(application, "no application listed");

const queued = await podkit.deploymentsCreate(1, 1, application.id);
assert.equal(queued.status, "queued");
assert.equal(queued.application_id, application.id);
const polled = await podkit.deploymentsGetOne(1, 1, application.id, queued.id);
assert.equal(polled.id, queued.id);

const events: string[] = [];
for await (const event of podkit.deploymentsBuildLogs(1, 1, application.id, queued.id)) {
	events.push(event.event);
	if (event.event === "end") break;
}
assert.equal(events.at(-1), "end");

await assert.rejects(podkit.applicationsList(1, 999), (error) => {
	assert.ok(error instanceof ApiError);
	assert.equal(error.status, 404);
	assert.equal(error.message, "project not found");
	return true;
});
await assert.rejects(new Podkit({ baseUrl }).projectsList(1), ApiError);

// An id a double cannot hold survives both ways.
const text = '{"id":281474976710656123,"name":"an id 281474976710656123","n":[1.5,-7]}';
const parsed = parseJson(text) as { id: bigint };
assert.equal(parsed.id, 281474976710656123n);
assert.equal(stringifyJson(parsed), text);
