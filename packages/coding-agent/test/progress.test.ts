import { describe, expect, it } from "vitest";
import { ProgressTracker } from "../src/core/progress.ts";

describe("ProgressTracker", () => {
	it("reports the silence since the last recorded event", () => {
		const tracker = new ProgressTracker();
		tracker.record("s1", 1_000);
		expect(tracker.facts("s1", 4_500)).toEqual({ subtaskId: "s1", silentMs: 3_500, alive: true, attempt: 1 });
	});

	it("reports zero silence before any event arrives", () => {
		const tracker = new ProgressTracker();
		tracker.setAlive("s1", true);
		expect(tracker.facts("s1", 9_000)?.silentMs).toBe(0);
	});

	it("tracks liveness and attempt count", () => {
		const tracker = new ProgressTracker();
		tracker.setAlive("s1", false);
		tracker.setAttempt("s1", 3);
		expect(tracker.facts("s1", 0)).toMatchObject({ alive: false, attempt: 3 });
	});

	it("lists every tracked subtask and forgets dropped ones", () => {
		const tracker = new ProgressTracker();
		tracker.record("s1", 1);
		tracker.record("s2", 2);
		expect(tracker.all(10).map((facts) => facts.subtaskId)).toEqual(["s1", "s2"]);
		tracker.drop("s1");
		expect(tracker.all(10).map((facts) => facts.subtaskId)).toEqual(["s2"]);
	});
});
