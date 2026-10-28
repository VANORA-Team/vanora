import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { fauxAssistantMessage } from "@earendil-works/pi-ai/compat";
import { afterEach, expect, it } from "vitest";
import { SessionHost } from "../../src/core/session-host.ts";
import { HOST_REPORT, HOST_RESULT, readHostState } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { createHarness, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];

afterEach(async () => {
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup(manager: SessionManager) {
	const root = await createHarness({ sessionManager: manager });
	harnesses.push(root);
	const children: Harness[] = [];
	const host = new SessionHost({
		createSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			children.push(child);
			return child.session;
		},
	});
	hosts.push(host);
	host.attach(root.session);
	return { root, host, children };
}

it.each([
	{ status: "completed", savedResult: true },
	{ status: "failed", savedResult: true },
	{ status: "cancelled", savedResult: true },
	{ status: "completed", savedResult: false },
] as const)(
	"recovers $status with savedResult=$savedResult before the ending state is written",
	async ({ status, savedResult }) => {
		const directory = await createHarness();
		harnesses.push(directory);
		const manager = SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions"));
		const original = await setup(manager);
		const child = await original.host.create({ parentId: original.root.session.sessionId });
		original.children[0].settingsManager.setRetryEnabled(false);
		original.children[0].setResponses([fauxAssistantMessage("earlier successful answer")]);
		await original.host.send(child.id, "earlier task");
		await original.host.wait(child.id);
		let release!: () => void;
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});
		original.children[0].appendResponses([
			async () => {
				await gate;
				return status === "completed"
					? fauxAssistantMessage("durable final report")
					: fauxAssistantMessage("durable final report", {
							stopReason: status === "failed" ? "error" : "aborted",
							errorMessage: status === "failed" ? "final request failed" : undefined,
						});
			},
		]);
		await original.host.send(child.id, "current task", {
			recipientId: original.root.session.sessionId,
			background: true,
		});
		original.host.detach(original.root.session.sessionId);
		release();
		const result = await original.host.wait(child.id);
		expect(result.status).toBe(status);
		const childManager = original.children[0].sessionManager;
		const entries = childManager.getEntries();
		const resultIndex = entries.findLastIndex((entry) => entry.type === "custom" && entry.customType === HOST_RESULT);
		const prefix = entries.slice(0, resultIndex + (savedResult ? 1 : 0));
		expect(readHostState(prefix)).toMatchObject({ execution: "running", delivery: { id: result.deliveryId } });
		const persisted = [childManager.getHeader(), ...prefix];
		await original.host.dispose();
		writeFileSync(childManager.getSessionFile()!, `${persisted.map((entry) => JSON.stringify(entry)).join("\n")}\n`);
		const restored = await setup(SessionManager.open(manager.getSessionFile()!));
		restored.root.setResponses([fauxAssistantMessage("restored report received")]);
		const notified = new Promise<void>((resolve) => {
			const unsubscribe = restored.root.session.subscribe((event) => {
				if (event.type === "agent_settled") {
					unsubscribe();
					resolve();
				}
			});
		});
		await restored.host.restore(restored.root.session.sessionId);
		await notified;
		const info = restored.host.inspect(child.id);
		if (savedResult) {
			expect(info.result).toEqual(result);
			expect(info.execution).toBe(status === "completed" ? "idle" : status);
		} else {
			expect(info.result).toMatchObject({ status: "interrupted", output: "" });
			expect(info.execution).toBe("interrupted");
		}
		expect(info.stage).toBe("working");
		expect(restored.children[0].faux.state.callCount).toBe(0);
		expect(
			restored.root.sessionManager
				.getEntries()
				.filter((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT),
		).toHaveLength(1);
	},
);
