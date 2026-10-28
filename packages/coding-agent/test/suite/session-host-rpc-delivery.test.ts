import { join } from "node:path";
import { fauxAssistantMessage } from "@earendil-works/pi-ai/compat";
import { afterEach, expect, it } from "vitest";
import { SessionHost } from "../../src/core/session-host.ts";
import { HOST_DELIVERED, HOST_REPORT } from "../../src/core/session-host-state.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { handleSubagentCommand } from "../../src/modes/rpc/rpc-subagents.ts";
import { createHarness, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];

afterEach(async () => {
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

async function setup(manager?: SessionManager) {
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

it("waits for a final result for a foreground RPC send", async () => {
	const { host, root, children } = await setup();
	const child = await host.create({ parentId: root.session.sessionId });
	let release!: () => void;
	let started!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	const active = new Promise<void>((resolve) => {
		started = resolve;
	});
	children[0].setResponses([
		async () => {
			started();
			await gate;
			return fauxAssistantMessage("foreground result");
		},
	]);
	let returned = false;
	const sending = handleSubagentCommand(host, root.session.sessionId, {
		type: "subagent_send",
		sessionId: child.id,
		message: "task",
		background: false,
	});
	void sending.then(() => {
		returned = true;
	});
	try {
		await active;
		expect(returned).toBe(false);
	} finally {
		release();
	}
	expect(await sending).toMatchObject({ sessionId: child.id, status: "completed", output: "foreground result" });
	expect(root.session.messages).toEqual([]);
});

it("returns background state immediately and reserves delivery while RPC waits", async () => {
	const { host, root, children } = await setup();
	const child = await host.create({ parentId: root.session.sessionId });
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	children[0].setResponses([
		async () => {
			await gate;
			return fauxAssistantMessage("background result");
		},
	]);
	root.setResponses([fauxAssistantMessage("unexpected duplicate report")]);
	const sending = await handleSubagentCommand(host, root.session.sessionId, {
		type: "subagent_send",
		sessionId: child.id,
		message: "task",
		background: true,
	});
	expect(sending).toMatchObject({ id: child.id, execution: "running" });
	const waiting = handleSubagentCommand(host, root.session.sessionId, { type: "subagent_wait", sessionId: child.id });
	release();
	expect(await waiting).toMatchObject({ sessionId: child.id, status: "completed", output: "background result" });
	await host.deliver(child.id);
	await root.session.waitForIdle();
	expect(root.session.messages).toEqual([]);
});

it.each([false, true])("restores RPC delivery correctly when receipt confirmation is %s", async (acknowledged) => {
	const directory = await createHarness();
	harnesses.push(directory);
	const manager = SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions"));
	const original = await setup(manager);
	const child = await original.host.create({ parentId: original.root.session.sessionId });
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	original.children[0].setResponses([
		async () => {
			await gate;
			return fauxAssistantMessage("persistent RPC result");
		},
	]);
	await handleSubagentCommand(original.host, original.root.session.sessionId, {
		type: "subagent_send",
		sessionId: child.id,
		message: "task",
		background: true,
	});
	const waiting = handleSubagentCommand(original.host, original.root.session.sessionId, {
		type: "subagent_wait",
		sessionId: child.id,
	});
	release();
	const received = await waiting;
	const result = await original.host.wait(child.id);
	expect(received).toEqual(result);
	if (!result.deliveryId) throw new Error("Result delivery receipt missing");
	await expect(
		handleSubagentCommand(original.host, original.root.session.sessionId, {
			type: "subagent_ack",
			sessionId: child.id,
			deliveryId: "unknown",
		}),
	).rejects.toThrow("Unknown subagent delivery receipt");
	if (acknowledged) {
		for (let confirmation = 0; confirmation < 2; confirmation++) {
			expect(
				await handleSubagentCommand(original.host, original.root.session.sessionId, {
					type: "subagent_ack",
					sessionId: child.id,
					deliveryId: result.deliveryId,
				}),
			).toEqual({ acknowledged: true });
		}
	}
	expect(
		original.children[0].sessionManager
			.getEntries()
			.filter((entry) => entry.type === "custom" && entry.customType === HOST_DELIVERED),
	).toHaveLength(acknowledged ? 1 : 0);
	expect(original.host.inspect(child.id).stage).toBe("working");
	await original.host.dispose();
	const restored = await setup(SessionManager.open(manager.getSessionFile()!));
	restored.root.setResponses([fauxAssistantMessage("recovered result received")]);
	const notified = acknowledged
		? Promise.resolve()
		: new Promise<void>((resolve) => {
				const unsubscribe = restored.root.session.subscribe((event) => {
					if (event.type === "agent_settled") {
						unsubscribe();
						resolve();
					}
				});
			});
	await restored.host.restore(restored.root.session.sessionId);
	await notified;
	await restored.host.deliver(child.id);
	expect(
		restored.root.sessionManager
			.getEntries()
			.filter((entry) => entry.type === "custom_message" && entry.customType === HOST_REPORT),
	).toHaveLength(acknowledged ? 0 : 1);
	expect((await restored.host.wait(child.id)).output).toBe("persistent RPC result");
	expect(restored.children[0].faux.state.callCount).toBe(0);
});

it("keeps another receiver's reservation when one waiting receiver cancels", async () => {
	const { host, root, children } = await setup();
	const child = await host.create({ parentId: root.session.sessionId });
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	children[0].setResponses([
		async () => {
			await gate;
			return fauxAssistantMessage("reserved result");
		},
	]);
	root.setResponses([fauxAssistantMessage("unexpected duplicate report")]);
	await host.send(child.id, "task", { recipientId: root.session.sessionId, background: true });
	const controller = new AbortController();
	const cancelled = host.wait(child.id, controller.signal, { reserveDelivery: true });
	const remaining = host.wait(child.id, undefined, { reserveDelivery: true });
	controller.abort();
	try {
		await expect(cancelled).rejects.toMatchObject({ name: "AbortError" });
	} finally {
		release();
	}
	await remaining;
	await host.deliver(child.id);
	await root.session.waitForIdle();
	expect(root.session.messages).toEqual([]);
});
