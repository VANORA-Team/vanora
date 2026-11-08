import { describe, expect, it, vi } from "vitest";
import { type DeliveryInput, runDelivery } from "../src/core/delivery.ts";

function setup(overrides: Partial<DeliveryInput> = {}) {
	const order: string[] = [];
	const merge = vi.fn(async () => {
		order.push("merge");
		return { commit: "abc123" };
	});
	const input: DeliveryInput = {
		fullCheck: [["npm", "run", "check"]],
		cwd: "/repo",
		run: async () => {
			order.push("check");
			return { exitCode: 0, output: "" };
		},
		rebase: async () => {
			order.push("rebase");
			return { state: "rebased", message: "rebased" };
		},
		pending: () => false,
		merge,
		...overrides,
	};
	return { input, order, merge };
}

describe("delivery pipeline", () => {
	it("rebases, runs the full checks and only then moves the mainline", async () => {
		const { input, order } = setup();
		expect(await runDelivery(input)).toMatchObject({ state: "passed", commit: "abc123" });
		expect(order).toEqual(["rebase", "check", "merge"]);
	});

	it("stops before the merge when a check fails and keeps its output", async () => {
		const { input, merge } = setup({
			run: async () => ({ exitCode: 1, output: "1 failing test\n" }),
		});
		const outcome = await runDelivery(input);
		expect(outcome.state).toBe("blocked");
		expect(merge).not.toHaveBeenCalled();
		if (outcome.state !== "blocked") throw new Error("expected blocked");
		expect(outcome.checks[0]).toMatchObject({ passed: false, detail: "1 failing test" });
	});

	it("hands a conflicting rebase to a worker and stops", async () => {
		const dispatch = vi.fn(async () => {});
		const { input, merge } = setup({
			rebase: async () => ({ state: "conflict", message: "conflict in a.ts" }),
			dispatchConflictWorker: dispatch,
		});
		expect((await runDelivery(input)).state).toBe("conflict");
		expect(dispatch).toHaveBeenCalledWith("conflict in a.ts");
		expect(merge).not.toHaveBeenCalled();
	});

	it("waits while the user still has a decision open", async () => {
		const { input, merge } = setup({ pending: () => true });
		expect((await runDelivery(input)).state).toBe("pending");
		expect(merge).not.toHaveBeenCalled();
	});

	it("runs checks in order and reports the first failure", async () => {
		const seen: string[] = [];
		const { input, merge } = setup({
			fullCheck: [["first"], ["second"], ["third"]],
			run: async (argv) => {
				seen.push(argv.join(" "));
				return { exitCode: argv[0] === "second" ? 2 : 0, output: "boom" };
			},
		});
		expect((await runDelivery(input)).state).toBe("blocked");
		expect(seen).toEqual(["first", "second"]);
		expect(merge).not.toHaveBeenCalled();
	});
});
