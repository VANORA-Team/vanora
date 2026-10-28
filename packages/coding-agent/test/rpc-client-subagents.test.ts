import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import type { JsonAgentSessionEvent } from "../src/modes/json-event.ts";
import { RpcClient } from "../src/modes/rpc/rpc-client.ts";
import type { JsonSessionHostEvent } from "../src/modes/rpc/rpc-types.ts";

const directories: string[] = [];
const clients: RpcClient[] = [];

afterEach(async () => {
	vi.useRealTimers();
	for (const client of clients.splice(0)) await client.stop();
	for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true });
});

it.each(["wait", "send"] as const)("%s waits beyond the ordinary RPC timeout and confirms receipt", async (action) => {
	const directory = mkdtempSync(join(tmpdir(), "pi-rpc-subagents-"));
	directories.push(directory);
	const script = join(directory, "child.mjs");
	writeFileSync(
		script,
		`
import { createInterface } from "node:readline";
const child = { id: "child", parentId: "parent", cwd: process.cwd(), stage: "working", execution: "idle", closed: false };
let waiting;
let acknowledged = false;
const output = (value) => process.stdout.write(JSON.stringify(value) + "\\n");
const reply = (command, data) => output({ id: command.id, type: "response", command: command.type, success: true, data });
createInterface({ input: process.stdin }).on("line", (line) => {
	const command = JSON.parse(line);
	if (command.type === "subagent_wait" || (command.type === "subagent_send" && !command.background)) {
		waiting = command;
		output({ type: "session_host_event", event: { type: "session_state", session: { ...child, execution: "running" } } });
	} else if (command.type === "subagent_stop") {
		if (waiting) reply(waiting, { sessionId: child.id, deliveryId: "receipt", status: "cancelled", output: "partial work" });
		reply(command, { ...child, execution: "cancelled" });
	} else if (command.type === "subagent_ack") {
		setTimeout(() => { acknowledged = true; reply(command, { acknowledged: true }); }, 20);
	} else if (command.type === "subagent_close") {
		if (!acknowledged) output({ id: command.id, type: "response", command: command.type, success: false, error: "result not acknowledged" });
		else reply(command, { ...child, closed: true });
	}
	else reply(command, child);
});
`,
	);
	const client = new RpcClient({ cliPath: script });
	clients.push(client);
	const rootEvents: JsonAgentSessionEvent[] = [];
	const childEvents: JsonSessionHostEvent[] = [];
	client.onEvent((event) => rootEvents.push(event));
	client.onSessionHostEvent((event) => childEvents.push(event));
	await client.start();
	expect(await client.createSubagent()).toMatchObject({ id: "child", parentId: "parent" });
	vi.useFakeTimers();
	let settled = false;
	const waiting = action === "wait" ? client.waitForSubagent("child") : client.sendToSubagent("child", "task");
	void waiting.then(
		() => {
			settled = true;
		},
		() => {
			settled = true;
		},
	);
	await vi.advanceTimersByTimeAsync(31_000);
	expect(settled).toBe(false);
	await client.stopSubagent("child");
	expect(await waiting).toEqual({
		sessionId: "child",
		deliveryId: "receipt",
		status: "cancelled",
		output: "partial work",
	});
	expect(rootEvents).toEqual([]);
	expect(childEvents).toEqual([
		{ type: "session_state", session: expect.objectContaining({ id: "child", execution: "running" }) },
	]);
	expect(await client.closeSubagent("child")).toMatchObject({ closed: true });
});
