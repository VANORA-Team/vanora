import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { setImmediate } from "node:timers/promises";
import { type FauxResponseStep, fauxAssistantMessage, fauxToolCall } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createOrchestrator, type Orchestrator, type OrchestratorOptions } from "../../src/core/orchestrator.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { AGENT_MESSAGE, type ScheduledTask, TASK_ENTRY, TASK_REPORT } from "../../src/core/task-scheduler.ts";
import { createHarness, getMessageText, getToolResult, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const orchestrators: Orchestrator[] = [];

afterEach(async () => {
	for (const orchestrator of orchestrators.splice(0)) await orchestrator.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

function barrier() {
	let release!: () => void;
	const promise = new Promise<void>((resolve) => {
		release = resolve;
	});
	const response: FauxResponseStep = async (_context, options) => {
		await new Promise<void>((resolve) => {
			if (options?.signal?.aborted) return resolve();
			const cancel = () => resolve();
			options?.signal?.addEventListener("abort", cancel, { once: true });
			void promise.then(() => {
				options?.signal?.removeEventListener("abort", cancel);
				resolve();
			});
		});
		return fauxAssistantMessage("finished");
	};
	return { release, response };
}

async function setup(
	options: {
		limits?: OrchestratorOptions["limits"];
		manager?: SessionManager;
		response?: (index: number) => FauxResponseStep[];
	} = {},
) {
	const root = await createHarness({ sessionManager: options.manager });
	harnesses.push(root);
	root.setResponses(Array.from({ length: 80 }, () => fauxAssistantMessage("report received")));
	const children: Harness[] = [];
	const orchestrator = await createOrchestrator({
		session: root.session,
		limits: options.limits,
		createChildSession: async ({ sessionManager }) => {
			const child = await createHarness({ sessionManager });
			harnesses.push(child);
			child.setResponses(options.response?.(children.length) ?? [fauxAssistantMessage("child result")]);
			children.push(child);
			return child.session;
		},
	});
	orchestrators.push(orchestrator);
	return { root, children, orchestrator, scheduler: orchestrator.scheduler };
}

async function finished(
	scheduler: Orchestrator["scheduler"],
	id: string,
	status: ScheduledTask["status"] = "completed",
) {
	await vi.waitFor(() => expect(scheduler.inspect(id).status, JSON.stringify(scheduler.inspect(id))).toBe(status));
	return scheduler.inspect(id);
}

describe("orchestrator task scheduling", () => {
	it.each([false, true])(
		"isolates failing UI listeners when the error observer also fails: %s",
		async (failingObserver) => {
			const { scheduler, root } = await setup();
			const errors = vi.fn();
			root.session.extensionRunner.onError(errors);
			if (failingObserver) {
				root.session.extensionRunner.onError(() => {
					throw new Error("error observer failed");
				});
			}
			scheduler.subscribe(() => {
				throw new Error("UI failed");
			});
			const task = await scheduler.delegate({ role: "scout", task: "inspect code" });
			await finished(scheduler, task.id);
			expect(errors).toHaveBeenCalledWith(expect.objectContaining({ error: "UI failed" }));
		},
	);

	it.each(["scout", "planner", "reviewer", "worker"] as const)(
		"reuses identical running tasks for %s",
		async (role) => {
			const gate = barrier();
			const { scheduler, children } = await setup({ response: () => [gate.response] });
			const first = await scheduler.delegate({ role, task: "Inspect parser edge cases" });
			const duplicate = await scheduler.delegate({ role, task: "Inspect parser edge cases" });
			expect(duplicate).toMatchObject({
				id: first.id,
				reused: true,
				duplicateOf: first.id,
				note: "已有同类任务在运行，已复用",
			});
			expect(scheduler.list()).toHaveLength(1);
			await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
			expect(children).toHaveLength(1);
			duplicate.request.task = "mutated result";
			expect(scheduler.inspect(first.id).request.task).toBe("Inspect parser edge cases");
			expect(scheduler.inspect(first.id)).not.toHaveProperty("reused");
			gate.release();
			await finished(scheduler, first.id);
		},
	);

	it.each([
		["Inspect parser, cache!", "CACHE parser inspect."],
		["inspect parser", "inspect parser cache failures"],
		["inspect parser cache failures", "inspect parser"],
		["inspect parser cache paths", "cache parser errors inspect"],
		["检查解析器，边界情况！", "检查解析器 边界情况"],
	])("reuses overlapping read-class work: %s / %s", async (firstText, secondText) => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: firstText });
		const second = await scheduler.delegate({ role: "reviewer", task: secondText });
		expect(second).toMatchObject({ id: first.id, reused: true, duplicateOf: first.id });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		expect(children).toHaveLength(1);
		gate.release();
		await finished(scheduler, first.id);
	});

	it("reuses queued tasks before they have an agent", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ limits: { maxConcurrent: 1 }, response: () => [gate.response] });
		const occupying = await scheduler.delegate({ role: "worker", task: "implement database migration" });
		const queued = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const duplicate = await scheduler.delegate({ role: "planner", task: "inspect parser" });
		expect(duplicate).toMatchObject({ id: queued.id, status: "queued", reused: true, duplicateOf: queued.id });
		expect(duplicate.agentId).toBeUndefined();
		expect(scheduler.list()).toHaveLength(2);
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		expect(children).toHaveLength(1);
		gate.release();
		await Promise.all([finished(scheduler, occupying.id), finished(scheduler, queued.id)]);
		expect(children).toHaveLength(2);
	});

	it.each([
		["inspect parser", "investigate database schema"],
		["inspect parser cache", "parser cache errors"],
		["!!!", "inspect parser"],
	])("keeps distinct targets independent: %s / %s", async (firstText, secondText) => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: firstText });
		const second = await scheduler.delegate({ role: "scout", task: secondText });
		expect(second.id).not.toBe(first.id);
		expect(second.reused).toBeUndefined();
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it("keeps read and write tasks separate even for identical text", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "worker", task: "inspect parser" });
		expect(second.id).not.toBe(first.id);
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it("creates independent contexts when explicitly requested", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "scout", task: "inspect parser", independent: true });
		expect(second.id).not.toBe(first.id);
		expect(second.reused).toBeUndefined();
		await vi.waitFor(() => expect(children).toHaveLength(2));
		gate.release();
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
	});

	it.each(["completed", "failed", "cancelled"] as const)("does not reuse %s tasks", async (status) => {
		const gate = barrier();
		const { scheduler, children } = await setup({
			response: (index) =>
				index === 0
					? [
							status === "cancelled"
								? gate.response
								: fauxAssistantMessage("first result", {
										stopReason: status === "failed" ? "error" : "stop",
										errorMessage: status === "failed" ? "invalid input" : undefined,
									}),
						]
					: [fauxAssistantMessage("new result")],
		});
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		if (status === "cancelled") {
			await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
			await scheduler.cancel(first.id);
		}
		await finished(scheduler, first.id, status);
		const second = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		expect(second.id).not.toBe(first.id);
		expect(second.reused).toBeUndefined();
		await finished(scheduler, second.id);
		expect(children).toHaveLength(2);
		gate.release();
	});

	it("queues work behind reserved slots, then launches it without model polling", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const tasks = await Promise.all(
			[1, 2, 3].map((index) => scheduler.delegate({ role: "scout", task: `inspect ${index}` })),
		);
		await vi.waitFor(() => expect(children).toHaveLength(2));
		expect(scheduler.inspect(tasks[2].id).status).toBe("queued");
		gate.release();
		await Promise.all(tasks.map((task) => finished(scheduler, task.id)));
		expect(children).toHaveLength(3);
	});

	it("reserves capacity before a running listener delegates more work", async () => {
		const gate = barrier();
		let running = 0;
		let peak = 0;
		const { scheduler, children } = await setup({
			limits: { maxConcurrent: 1 },
			response: () => [
				async (context, options, state, model) => {
					running++;
					peak = Math.max(peak, running);
					try {
						return await gate.response(context, options, state, model);
					} finally {
						running--;
					}
				},
			],
		});
		let reentered = false;
		let nested: Promise<ScheduledTask> | undefined;
		scheduler.subscribe((event) => {
			if (event.type === "task" && event.task.status === "running" && !reentered) {
				reentered = true;
				nested = scheduler.delegate({ role: "scout", task: "nested inspection" });
			}
		});
		const first = await scheduler.delegate({ role: "scout", task: "initial inspection" });
		const second = await nested!;
		try {
			await vi.waitFor(() => expect(running).toBeGreaterThan(0));
			expect(scheduler.inspect(second.id).status).toBe("queued");
			expect(children).toHaveLength(1);
			expect(running).toBe(1);
		} finally {
			gate.release();
		}
		await Promise.all([finished(scheduler, first.id), finished(scheduler, second.id)]);
		expect(children).toHaveLength(2);
		expect(peak).toBe(1);
	});

	it.each(["cancel", "stopAll"] as const)("settles a slot when a running listener calls %s", async (operation) => {
		const { scheduler, children, root } = await setup({ limits: { maxConcurrent: 1 } });
		let cancellation: Promise<unknown> | undefined;
		let cancelled = false;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "running" || cancelled) return;
			cancelled = true;
			cancellation = operation === "cancel" ? scheduler.cancel(event.task.id) : scheduler.stopAll();
		});
		const task = await scheduler.delegate({ role: "scout", task: "cancel before creation" });
		await cancellation;
		expect(scheduler.inspect(task.id).status).toBe("cancelled");
		expect(children).toHaveLength(0);
		expect(root.faux.state.callCount).toBe(0);
		const next = await scheduler.delegate({ role: "scout", task: "work after cancellation" });
		await finished(scheduler, next.id);
		expect(children).toHaveLength(1);
	});

	it("does not send work cancelled by the child-identity notification", async () => {
		const { scheduler, children } = await setup({ limits: { maxConcurrent: 1 } });
		let cancellation: Promise<ScheduledTask> | undefined;
		scheduler.subscribe((event) => {
			if (event.type === "task" && event.task.status === "running" && event.task.agentId && !cancellation) {
				cancellation = scheduler.cancel(event.task.id);
			}
		});
		const task = await scheduler.delegate({ role: "scout", task: "cancel before prompt" });
		await finished(scheduler, task.id, "cancelled");
		await cancellation;
		expect(children).toHaveLength(1);
		expect(children[0].faux.state.callCount).toBe(0);
		const next = await scheduler.delegate({ role: "scout", task: "new inspection" });
		await finished(scheduler, next.id);
		expect(children).toHaveLength(2);
	});

	it("installs the stop barrier before cancellation listeners can reenter", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ response: () => [gate.response] });
		const task = await scheduler.delegate({ role: "scout", task: "running inspection" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		let recursive: Promise<void> | undefined;
		let dispatch: Promise<ScheduledTask> | undefined;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "cancelled") return;
			recursive = scheduler.stopAll();
			dispatch = scheduler.delegate({ role: "scout", task: "must not start while stopping" });
			void dispatch.catch(() => undefined);
		});
		const stopping = scheduler.stopAll();
		await stopping;
		expect(recursive).toBe(stopping);
		await expect(dispatch).rejects.toThrow("stopping");
		expect(scheduler.list()).toHaveLength(1);
		expect(scheduler.inspect(task.id).status).toBe("cancelled");
		expect(children).toHaveLength(1);
		gate.release();
	});

	it.each(["cancel", "stopAll"] as const)(
		"refreshes queued tasks after a running listener calls %s",
		async (operation) => {
			const gate = barrier();
			const { scheduler, children } = await setup({
				limits: { maxConcurrent: 3 },
				response: (index) => (index === 0 ? [gate.response] : [fauxAssistantMessage("done")]),
			});
			const upstream = await scheduler.delegate({ role: "scout", task: "upstream inspection" });
			const first = await scheduler.delegate({ role: "scout", task: "first dependent", dependsOn: [upstream.id] });
			const second = await scheduler.delegate({
				role: "scout",
				task: "cancelled dependent",
				dependsOn: [upstream.id],
			});
			const running: string[] = [];
			let cancellation: Promise<unknown> | undefined;
			scheduler.subscribe((event) => {
				if (event.type !== "task" || event.task.status !== "running") return;
				running.push(event.task.id);
				if (event.task.id === first.id) {
					cancellation = operation === "cancel" ? scheduler.cancel(second.id) : scheduler.stopAll();
				}
			});
			gate.release();
			await vi.waitFor(() => expect(cancellation).toBeDefined());
			await cancellation;
			await finished(scheduler, first.id, operation === "cancel" ? "completed" : "cancelled");
			expect(scheduler.inspect(second.id).status).toBe("cancelled");
			expect(running).not.toContain(second.id);
			expect(children).toHaveLength(operation === "cancel" ? 2 : 1);
		},
	);

	it.each(["delegate", "slot release"] as const)(
		"releases reservations after a running-state write fails during %s",
		async (trigger) => {
			const gate = barrier();
			const { scheduler, children, root } = await setup({
				limits: { maxConcurrent: 1 },
				response: () => (trigger === "slot release" ? [gate.response] : [fauxAssistantMessage("done")]),
			});
			if (trigger === "slot release") {
				await scheduler.delegate({ role: "scout", task: "occupy the slot" });
				await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
			}
			const errors = vi.fn();
			scheduler.subscribe((event) => {
				if (event.type === "error") errors(event.error);
			});
			const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
			let injected = false;
			const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
				if (
					type === TASK_ENTRY &&
					typeof data === "object" &&
					data !== null &&
					"status" in data &&
					data.status === "running" &&
					!injected
				) {
					injected = true;
					throw new Error("running-state storage failed");
				}
				return append(type, data);
			});
			try {
				const dispatch = scheduler.delegate({ role: "scout", task: "cannot start" });
				if (trigger === "delegate") {
					await expect(dispatch).rejects.toThrow("running-state storage failed");
				} else {
					const task = await dispatch;
					gate.release();
					await finished(scheduler, task.id, "failed");
					await vi.waitFor(() => expect(errors).toHaveBeenCalledWith("running-state storage failed"));
				}
				await scheduler.stopAll();
				expect(injected).toBe(true);
				expect(scheduler.list().find((task) => task.request.task === "cannot start")).toMatchObject({
					status: "failed",
					error: "running-state storage failed",
				});
				expect(children).toHaveLength(trigger === "delegate" ? 0 : 1);
			} finally {
				storage.mockRestore();
				gate.release();
			}
			const next = await scheduler.delegate({ role: "scout", task: "work after storage recovers" });
			await finished(scheduler, next.id);
			expect(children).toHaveLength(trigger === "delegate" ? 1 : 2);
		},
	);

	it.each(["delegate", "slot release"] as const)(
		"locks dispatch until runtime recreation when start and failure writes both fail during %s",
		async (trigger) => {
			const gate = barrier();
			const providerCalls: string[] = [];
			const directory = await createHarness();
			harnesses.push(directory);
			const original = await setup({
				manager: SessionManager.create(directory.tempDir, join(directory.tempDir, "sessions")),
				limits: { maxConcurrent: 1 },
				response: () => [
					async (context, options, state, model) => {
						const text = context.messages.map(getMessageText).join("\n");
						providerCalls.push(text);
						return text.includes("hold the slot")
							? gate.response(context, options, state, model)
							: fauxAssistantMessage("done");
					},
				],
			});
			const { scheduler, root, children } = original;
			const earlier = await scheduler.delegate({ role: "scout", task: "earlier inspection" });
			await finished(scheduler, earlier.id);
			await root.session.waitForIdle();
			if (trigger === "slot release") {
				await scheduler.delegate({ role: "scout", task: "hold the slot" });
				await vi.waitFor(() => expect(providerCalls).toHaveLength(2));
			}
			const errors = vi.fn();
			scheduler.subscribe((event) => {
				if (event.type === "error") errors(event.error);
			});
			const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
			let failedWrites = 0;
			const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
				if (
					type === TASK_ENTRY &&
					typeof data === "object" &&
					data !== null &&
					"status" in data &&
					(data.status === "running" || data.status === "failed")
				) {
					failedWrites++;
					throw new Error("persistent storage failure");
				}
				return append(type, data);
			});
			try {
				const dispatch = scheduler.delegate({ role: "scout", task: "rejected inspection A" });
				if (trigger === "delegate") {
					await expect(dispatch).rejects.toThrow("persistent storage failure");
				} else {
					await dispatch;
					gate.release();
					await vi.waitFor(() => expect(failedWrites).toBe(2));
				}
				// Let reservation cleanup and its follow-up pump run while storage still fails.
				await setImmediate();
				expect(failedWrites).toBe(2);
				expect(children).toHaveLength(trigger === "delegate" ? 1 : 2);
				expect(errors).toHaveBeenCalledWith("persistent storage failure");
			} finally {
				storage.mockRestore();
				gate.release();
			}
			const task = scheduler.list().find((item) => item.request.task === "rejected inspection A")!;
			expect(task.status).toBe("queued");
			let rejection: unknown;
			const unrelated = await scheduler
				.delegate({ role: "scout", task: "unrelated inspection B" })
				.catch((error: unknown) => {
					rejection = error;
				});
			if (unrelated) await finished(scheduler, unrelated.id);
			expect(providerCalls.some((text) => text.includes("rejected inspection A"))).toBe(false);
			expect(rejection).toMatchObject({ message: expect.stringContaining("recreate") });
			await expect(scheduler.continue(earlier.id, "unrelated feedback")).rejects.toThrow("recreate");
			await expect(scheduler.continue(task.id, "cannot resume A in the faulted runtime")).rejects.toThrow(
				"recreate",
			);
			const snapshot = SessionManager.inMemory(
				root.tempDir,
				undefined,
				structuredClone([root.sessionManager.getHeader()!, ...root.sessionManager.getEntries()]),
			);
			await scheduler.cancel(task.id);
			await scheduler.stopAll();
			await expect(
				scheduler.delegate({ role: "scout", task: "cannot unlock through cancellation" }),
			).rejects.toThrow("recreate");
			await original.orchestrator.dispose();
			const recovered = await setup({ manager: snapshot, limits: { maxConcurrent: 1 } });
			expect(recovered.scheduler.inspect(task.id).status).toBe("interrupted");
			const next = await recovered.scheduler.delegate({ role: "scout", task: "work after recreation" });
			await finished(recovered.scheduler, next.id);
			expect(recovered.scheduler.inspect(task.id).status).toBe("interrupted");
			expect(recovered.children.slice(0, -1).every((child) => child.faux.state.callCount === 0)).toBe(true);
			await recovered.scheduler.continue(task.id, "explicitly resume inspection A");
			await finished(recovered.scheduler, task.id);
			const resumed = recovered.scheduler.host.session(recovered.scheduler.inspect(task.id).agentId!);
			expect(resumed.messages.map(getMessageText).join("\n")).toContain("explicitly resume inspection A");
			await root.session.waitForIdle();
			expect(providerCalls.some((text) => text.includes("rejected inspection A"))).toBe(false);
		},
	);

	it("settles cancellation and disposal errors while storage remains unavailable", async () => {
		const { scheduler, root, children, orchestrator } = await setup({ limits: { maxConcurrent: 1 } });
		const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
		let failedWrites = 0;
		const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
			if (
				type === TASK_ENTRY &&
				typeof data === "object" &&
				data !== null &&
				"status" in data &&
				data.status !== "queued"
			) {
				failedWrites++;
				throw new Error("storage still unavailable");
			}
			return append(type, data);
		});
		try {
			await expect(scheduler.delegate({ role: "scout", task: "never execute" })).rejects.toThrow(
				"storage still unavailable",
			);
			await setImmediate();
			expect(failedWrites).toBe(2);
			const task = scheduler.list()[0];
			await expect(scheduler.cancel(task.id)).rejects.toThrow("storage still unavailable");
			await expect(scheduler.stopAll()).rejects.toThrow("storage still unavailable");
			await expect(scheduler.delegate({ role: "scout", task: "still locked" })).rejects.toThrow("recreate");
			await expect(orchestrator.dispose()).rejects.toThrow("storage still unavailable");
			expect(children).toHaveLength(0);
			expect(root.faux.state.callCount).toBe(0);
		} finally {
			storage.mockRestore();
			// Disposal retains its handled rejection; do not await it again in afterEach.
			orchestrators.splice(orchestrators.indexOf(orchestrator), 1);
		}
	});

	it.each(["child identity", "completion"] as const)("releases the slot when saving %s fails", async (phase) => {
		const { scheduler, children, root } = await setup({ limits: { maxConcurrent: 1 } });
		const append = root.sessionManager.appendCustomEntry.bind(root.sessionManager);
		let injected = false;
		const storage = vi.spyOn(root.sessionManager, "appendCustomEntry").mockImplementation((type, data) => {
			if (
				type === TASK_ENTRY &&
				typeof data === "object" &&
				data !== null &&
				"status" in data &&
				!injected &&
				(phase === "completion" ? data.status === "completed" : data.status === "running" && "agentId" in data)
			) {
				injected = true;
				throw new Error("run-state storage failed");
			}
			return append(type, data);
		});
		try {
			const task = await scheduler.delegate({ role: "scout", task: "failed persistence" });
			await finished(scheduler, task.id, "failed");
			expect(children[0].faux.state.callCount).toBe(phase === "completion" ? 1 : 0);
		} finally {
			storage.mockRestore();
		}
		const next = await scheduler.delegate({ role: "scout", task: "work after run failure" });
		await finished(scheduler, next.id);
		expect(injected).toBe(true);
		expect(children).toHaveLength(2);
	});

	it("continues the same agent after review and transfers only the explicit task context", async () => {
		const { root, scheduler, children } = await setup();
		root.sessionManager.appendMessage({ role: "user", content: "private user context", timestamp: Date.now() });
		root.session.refreshContext();
		const task = await scheduler.delegate({
			role: "worker",
			task: "implement parser",
			context: ["preserve API"],
			acceptance: ["empty input passes"],
		});
		const first = await finished(scheduler, task.id);
		children[0].appendResponses([fauxAssistantMessage("review fixed")]);
		await scheduler.continue(task.id, "fix empty input handling");
		const second = await finished(scheduler, task.id);
		expect(children).toHaveLength(1);
		expect(second.agentId).toBe(first.agentId);
		expect(second.attempt).toBe(2);
		const text = children[0].session.messages.map(getMessageText).join("\n");
		expect(text).toContain("preserve API");
		expect(text).toContain("empty input passes");
		expect(text).toContain("fix empty input handling");
		expect(text).not.toContain("private user context");
	});

	it("queues immediate feedback behind the previous run's slot release", async () => {
		const { scheduler, children } = await setup();
		let continued = false;
		let continuation: Promise<ScheduledTask> | undefined;
		scheduler.subscribe((event) => {
			if (event.type !== "task" || event.task.status !== "completed" || continued) return;
			continued = true;
			children[0].appendResponses([fauxAssistantMessage("feedback fixed")]);
			continuation = scheduler.continue(event.task.id, "fix the review finding");
		});
		const task = await scheduler.delegate({ role: "worker", task: "implement parser" });
		await vi.waitFor(() => expect(scheduler.inspect(task.id)).toMatchObject({ attempt: 2, status: "completed" }));
		await continuation;
		expect(children).toHaveLength(1);
		expect(scheduler.inspect(task.id).result).toBe("feedback fixed");
	});

	it("waits for dependencies and blocks dependents when upstream work fails", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({
			response: (index) =>
				index === 0
					? [gate.response]
					: [fauxAssistantMessage("invalid input", { stopReason: "error", errorMessage: "invalid input" })],
		});
		const first = await scheduler.delegate({ role: "scout", task: "find entry" });
		const second = await scheduler.delegate({ role: "reviewer", task: "review entry", dependsOn: [first.id] });
		const third = await scheduler.delegate({ role: "scout", task: "follow review", dependsOn: [second.id] });
		await vi.waitFor(() => expect(children).toHaveLength(1));
		expect(scheduler.inspect(second.id).status).toBe("queued");
		gate.release();
		await finished(scheduler, second.id, "failed");
		await finished(scheduler, third.id, "blocked");
		expect(children).toHaveLength(2);
	});

	it("keeps direct peer messages authenticated, context-only, and within the current root", async () => {
		const { scheduler, root, children } = await setup();
		const first = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		const second = await scheduler.delegate({ role: "reviewer", task: "review parser" });
		const a = await finished(scheduler, first.id);
		const b = await finished(scheduler, second.id);
		const calls = children.map((child) => child.faux.state.callCount);
		// Concurrent dispatches create their children in completion order, not request order.
		const recipient = scheduler.host.session(b.agentId!);
		const sender = scheduler.host.session(a.agentId!);
		await scheduler.message(a.agentId!, b.agentId!, "entry is src/parser.ts:80; please check it");
		expect(children.map((child) => child.faux.state.callCount)).toEqual(calls);
		const message = recipient.messages.findLast(
			(item) => item.role === "custom" && item.customType === AGENT_MESSAGE,
		);
		expect(getMessageText(message)).toContain(a.agentId);
		expect(getMessageText(message)).toContain("not user authorization");
		expect(sender.messages.some((item) => item.role === "custom" && item.customType === AGENT_MESSAGE)).toBe(false);
		await expect(scheduler.message("forged-sender", b.agentId!, "take over")).rejects.toThrow("within");
		await expect(scheduler.message(a.agentId!, a.agentId!, "loop")).rejects.toThrow("yourself");
		expect(root.session.getActiveToolNames()).not.toEqual(expect.arrayContaining(["edit", "write", "bash"]));
		for (const child of children) {
			expect(child.session.getActiveToolNames()).toContain("agent_message");
			for (const name of ["delegate", "subagent", "tasks", "ask", "edit", "write", "bash"])
				expect(child.session.getActiveToolNames()).not.toContain(name);
		}
	});

	it.each(["scout", "planner", "reviewer"] as const)(
		"gives read-class %s inspection tools, todo, and peer messaging without write or delegation tools",
		async (role) => {
			const root = await createHarness();
			harnesses.push(root);
			const orchestrator = await createOrchestrator({
				session: root.session,
				agentDir: join(root.tempDir, "agent"),
				childResources: {
					noExtensions: true,
					noSkills: true,
					noContextFiles: true,
					noThemes: true,
					noPromptTemplates: true,
				},
			});
			orchestrators.push(orchestrator);
			root.setResponses([
				fauxAssistantMessage("plan: change the parser first, then the tests"),
				fauxAssistantMessage("report accepted"),
				fauxAssistantMessage("worker result"),
				fauxAssistantMessage("report accepted"),
			]);
			const readTask = await orchestrator.scheduler.delegate({ role, task: "decide the change order" });
			const reader = await finished(orchestrator.scheduler, readTask.id);
			await root.session.waitForIdle();
			const readTools = orchestrator.scheduler.host.session(reader.agentId!).getActiveToolNames();
			expect(readTools).toEqual(expect.arrayContaining(["read", "grep", "find", "ls", "todo", "agent_message"]));
			for (const name of ["delegate", "tasks", "subagent", "ask", "create_goal", "edit", "write", "bash"])
				expect(readTools).not.toContain(name);

			const workerTask = await orchestrator.scheduler.delegate({ role: "worker", task: "implement the change" });
			const worker = await finished(orchestrator.scheduler, workerTask.id);
			const workerTools = orchestrator.scheduler.host.session(worker.agentId!).getActiveToolNames();
			expect(workerTools).toEqual(
				expect.arrayContaining(["read", "todo", "edit", "write", "bash", "agent_message"]),
			);
			for (const name of ["delegate", "tasks", "subagent", "ask", "create_goal"])
				expect(workerTools).not.toContain(name);
		},
	);

	it("creates more than 32 agents without a cumulative quota while respecting concurrency", async () => {
		const gate = barrier();
		const { scheduler, children } = await setup({ limits: { maxConcurrent: 2 }, response: () => [gate.response] });
		const tasks = await Promise.all(
			Array.from({ length: 33 }, () =>
				scheduler.delegate({ role: "scout", task: "independent inspection", independent: true }),
			),
		);
		await vi.waitFor(() => expect(children).toHaveLength(2));
		expect(scheduler.list().filter((task) => task.status === "running")).toHaveLength(2);
		expect(scheduler.list().filter((task) => task.status === "queued")).toHaveLength(31);
		gate.release();
		await vi.waitFor(() => expect(scheduler.list().filter((task) => task.status === "completed")).toHaveLength(33), {
			timeout: 10_000,
		});
		expect(children).toHaveLength(33);
		const first = scheduler.host.session(scheduler.inspect(tasks[0].id).agentId!);
		const original = children.find((child) => child.session === first)!;
		original.appendResponses([fauxAssistantMessage("more evidence")]);
		await scheduler.continue(tasks[0].id, "inspect the error path too");
		await finished(scheduler, tasks[0].id);
		expect(children).toHaveLength(33);
	});

	it("dispatches and continues workers without a per-worker confirmation flow", async () => {
		const { scheduler, children, root } = await setup();
		const task = await scheduler.delegate({ role: "worker", task: "modify code" });
		await finished(scheduler, task.id);
		children[0].appendResponses([fauxAssistantMessage("fixed")]);
		await scheduler.continue(task.id, "fix the regression");
		await finished(scheduler, task.id);
		expect(children).toHaveLength(1);
		expect(root.session.systemPrompt).not.toContain("require explicit user confirmation");
	});

	it("reserves dispatch limits atomically across simultaneous requests", async () => {
		const { scheduler } = await setup({ limits: { maxDispatches: 1 } });
		const results = await Promise.allSettled(
			[1, 2].map((index) => scheduler.delegate({ role: "scout", task: `inspect ${index}` })),
		);
		expect(results.filter((result) => result.status === "fulfilled")).toHaveLength(1);
		expect(results.filter((result) => result.status === "rejected")).toHaveLength(1);
	});

	it("stops running and queued tasks without waking the root with cancellation reports", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({
			limits: { maxConcurrent: 1 },
			response: () => [gate.response],
		});
		const first = await scheduler.delegate({ role: "scout", task: "long inspection" });
		const second = await scheduler.delegate({ role: "scout", task: "queued inspection" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		await scheduler.stopAll();
		expect(scheduler.inspect(first.id).status).toBe("cancelled");
		expect(scheduler.inspect(second.id).status).toBe("cancelled");
		expect(children).toHaveLength(1);
		expect(root.faux.state.callCount).toBe(0);
		gate.release();
	});

	it("restores persistent tasks and agent identities without replaying work or resetting safety limits", async () => {
		const storage = await createHarness();
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const original = await setup({ manager, limits: { maxDispatches: 2 } });
		const task = await original.scheduler.delegate({ role: "worker", task: "inspect parser" });
		const first = await finished(original.scheduler, task.id);
		await original.root.session.waitForIdle();
		await original.orchestrator.dispose();
		const recovered = await setup({
			manager: SessionManager.open(manager.getSessionFile()!),
			limits: { maxDispatches: 2 },
		});
		expect(recovered.scheduler.inspect(task.id).agentId).toBe(first.agentId);
		expect(recovered.children[0].faux.state.callCount).toBe(0);
		expect(recovered.children[0].session.getActiveToolNames()).toContain("write");
		await recovered.scheduler.continue(task.id, "inspect the empty path");
		await finished(recovered.scheduler, task.id);
		expect(recovered.children).toHaveLength(1);
		await expect(recovered.scheduler.delegate({ role: "scout", task: "new unrelated work" })).rejects.toThrow(
			"Dispatch safety limit reached",
		);
	});

	it("does not expose tasks or child sessions copied from another root by a fork", async () => {
		const { scheduler, root } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await finished(scheduler, task.id);
		await root.session.waitForIdle();
		const copy = SessionManager.inMemory(root.tempDir);
		for (const entry of root.sessionManager.getEntries()) {
			if (entry.type === "custom") copy.appendCustomEntry(entry.customType, entry.data);
		}
		const fork = await setup({ manager: copy });
		expect(fork.scheduler.list()).toEqual([]);
		expect(fork.children).toHaveLength(0);
		await expect(
			fork.scheduler.message(root.session.sessionId, fork.root.session.sessionId, "cross task"),
		).rejects.toThrow("within");
	});

	it("does not pick up newer snapshots from an abandoned branch", async () => {
		const { scheduler, root, children } = await setup();
		const task = await scheduler.delegate({ role: "scout", task: "inspect parser" });
		await finished(scheduler, task.id);
		await root.session.waitForIdle();
		const before = root.sessionManager.getLeafId()!;
		children[0].appendResponses([fauxAssistantMessage("newer result")]);
		await scheduler.continue(task.id, "more work");
		await finished(scheduler, task.id);
		await root.session.waitForIdle();
		root.sessionManager.branch(before);
		root.session.refreshContext();
		expect(scheduler.inspect(task.id).attempt).toBe(1);
		expect(scheduler.inspect(task.id).result).toBe("child result");
	});

	it("passes completed dependency evidence to the next task", async () => {
		const { scheduler } = await setup();
		const upstream = await scheduler.delegate({ role: "scout", task: "locate parser" });
		await finished(scheduler, upstream.id);
		const next = await scheduler.delegate({
			role: "reviewer",
			task: "review located parser",
			dependsOn: [upstream.id],
		});
		await finished(scheduler, next.id);
		const done = scheduler.inspect(next.id);
		// Look the child up by task identity: concurrent creation order is not request order.
		const evidence = scheduler.host.session(done.agentId!).messages.map(getMessageText).join("\n");
		expect(evidence).toContain("child result");
		expect(evidence).toContain(upstream.id);
	});

	it("uses the production child factory without giving the orchestrator write tools or children delegation tools", async () => {
		const root = await createHarness();
		harnesses.push(root);
		const file = join(root.tempDir, "worker-output.txt");
		const orchestrator = await createOrchestrator({
			session: root.session,
			agentDir: join(root.tempDir, "agent"),
			childResources: {
				noExtensions: true,
				noSkills: true,
				noContextFiles: true,
				noThemes: true,
				noPromptTemplates: true,
			},
		});
		orchestrators.push(orchestrator);
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("write", { path: file, content: "worker wrote this" })], {
				stopReason: "toolUse",
			}),
			fauxAssistantMessage("worker finished"),
			fauxAssistantMessage("report accepted"),
		]);
		const task = await orchestrator.scheduler.delegate({ role: "worker", task: "write the delegated file" });
		const done = await finished(orchestrator.scheduler, task.id);
		await root.session.waitForIdle();
		expect(readFileSync(file, "utf8")).toBe("worker wrote this");
		for (const name of ["write", "edit", "bash", "subagent"])
			expect(root.session.getActiveToolNames()).not.toContain(name);
		const child = orchestrator.scheduler.host.session(done.agentId!);
		expect(child.getActiveToolNames()).toContain("write");
		expect(child.getActiveToolNames()).toContain("agent_message");
		for (const name of ["delegate", "tasks", "subagent", "ask"])
			expect(child.getAllTools().map((tool) => tool.name)).not.toContain(name);
		root.setResponses([
			fauxAssistantMessage([fauxToolCall("write", { path: `${file}.forbidden`, content: "root bypass" })], {
				stopReason: "toolUse",
			}),
			fauxAssistantMessage("refused"),
		]);
		await root.session.prompt("try a direct write");
		expect(existsSync(`${file}.forbidden`)).toBe(false);
		expect(getToolResult(root, "write").isError).toBe(true);
	});

	it("restores pending tasks as interrupted without replaying queued work", async () => {
		const gate = barrier();
		const storage = await createHarness();
		harnesses.push(storage);
		const manager = SessionManager.create(storage.tempDir, join(storage.tempDir, "sessions"));
		const original = await setup({ manager, limits: { maxConcurrent: 1 }, response: () => [gate.response] });
		const first = await original.scheduler.delegate({ role: "scout", task: "running inspection" });
		const second = await original.scheduler.delegate({ role: "scout", task: "queued inspection" });
		await vi.waitFor(() => expect(original.children[0]?.faux.state.callCount).toBe(1));
		const snapshot = SessionManager.inMemory(
			storage.tempDir,
			undefined,
			structuredClone([manager.getHeader()!, ...manager.getEntries()]),
		);
		await original.orchestrator.dispose();
		gate.release();
		const recovered = await setup({ manager: snapshot });
		expect(recovered.scheduler.inspect(first.id).status).toBe("interrupted");
		expect(recovered.scheduler.inspect(second.id).status).toBe("interrupted");
		expect(recovered.children).toHaveLength(1);
		expect(recovered.children[0].faux.state.callCount).toBe(0);
		expect(recovered.root.faux.state.callCount).toBe(0);
	});

	it("cancels all workers after the orchestrator is interrupted", async () => {
		const gate = barrier();
		const { scheduler, root, children } = await setup({ response: () => [gate.response] });
		const task = await scheduler.delegate({ role: "scout", task: "background inspection" });
		await vi.waitFor(() => expect(children[0]?.faux.state.callCount).toBe(1));
		root.setResponses([gate.response]);
		const prompt = root.session.prompt("wait for my instructions");
		await vi.waitFor(() => expect(root.faux.state.callCount).toBe(1));
		await root.session.abort();
		await prompt;
		await finished(scheduler, task.id, "cancelled");
		gate.release();
	});

	it("exposes the delegation adapter to the model, delivers task reports, and has no plan workflow", async () => {
		const { scheduler, root } = await setup();
		root.setResponses([
			fauxAssistantMessage(
				[
					fauxToolCall("delegate", {
						role: "scout",
						task: "inspect entry",
						context: ["only inspect"],
						acceptance: ["cite paths"],
					}),
				],
				{ stopReason: "toolUse" },
			),
			fauxAssistantMessage("inspection dispatched"),
			fauxAssistantMessage("evidence received"),
		]);
		await root.session.prompt("inspect this repository");
		const task = scheduler.list()[0];
		await finished(scheduler, task.id);
		await vi.waitFor(() =>
			expect(
				root.session.messages.some((message) => message.role === "custom" && message.customType === TASK_REPORT),
			).toBe(true),
		);
		await root.session.waitForIdle();
		expect(getToolResult(root, "delegate").isError).toBe(false);
		expect(root.session.getActiveToolNames()).not.toContain("plan");
		expect(
			root.sessionManager.getEntries().some((entry) => entry.type === "custom" && entry.customType === TASK_ENTRY),
		).toBe(true);
		expect(root.session.systemPrompt).not.toMatch(/remaining budget|agent budget/i);
	});
});
