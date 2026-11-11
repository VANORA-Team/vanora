import { fauxAssistantMessage } from "vanora/ai/compat";
import { afterEach, describe, expect, it, vi } from "vitest";
import { JOB_RESULT, killJob, listJobs, readJob, startJob } from "../../src/core/jobs.ts";
import { createJobOutputTool } from "../../src/core/tools/jobs.ts";
import { createHarness, getMessageText, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];

afterEach(() => {
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

describe("background jobs", () => {
	it("delivers a finished job as an event that starts a turn in an idle session", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		harness.setResponses([fauxAssistantMessage("saw the job")]);
		const job = startJob({
			command: "npm test",
			cwd: harness.tempDir,
			sessionId: harness.session.sessionId,
			kill: () => {},
			background: true,
		});
		job.update("all green\n");
		job.finish("exited", 0);
		await vi.waitFor(() => expect(harness.faux.state.callCount).toBe(1));
		await harness.session.waitForIdle();
		const message = harness.session.messages.find((item) => item.role === "custom" && item.customType === JOB_RESULT);
		expect(getMessageText(message)).toContain(`Background job ${job.id} finished (exit 0): npm test`);
		expect(harness.session.messages.some((item) => item.role === "user")).toBe(false);
		expect(harness.session.getLastAssistantText()).toBe("saw the job");
	});

	it("scopes reading, killing and listing jobs to the session that started them", async () => {
		let killed = false;
		const job = startJob({
			command: "sleep 60",
			cwd: process.cwd(),
			sessionId: "session-a",
			kill: () => {
				killed = true;
			},
			background: false,
		});
		expect(readJob(job.id, "session-b")).toBeUndefined();
		expect(killJob(job.id, "session-b")).toBeUndefined();
		expect(killed).toBe(false);
		expect(listJobs("session-b").map((item) => item.id)).not.toContain(job.id);
		expect(listJobs("session-a").map((item) => item.id)).toContain(job.id);
		await expect(
			createJobOutputTool("session-b").execute("call", { id: job.id }, undefined, undefined),
		).rejects.toThrow(`Unknown job: ${job.id}`);
		expect(killJob(job.id, "session-a")?.status).toBe("killed");
		expect(killed).toBe(true);
	});
});
