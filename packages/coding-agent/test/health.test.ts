import { describe, expect, it } from "vitest";
import { HealthBoard } from "../src/core/health.ts";

describe("HealthBoard", () => {
	it("refuses a second claim for the same name", () => {
		const board = new HealthBoard();
		board.claim("scheduler");
		expect(() => board.claim("scheduler")).toThrow('Health entry "scheduler" is already claimed');
	});

	it("reads back a written state", () => {
		const board = new HealthBoard();
		board.claim("scheduler").set("ready");
		expect(board.snapshot()).toEqual({ scheduler: "ready" });
	});

	it("ignores writes after release and allows reclaiming the name", () => {
		const board = new HealthBoard();
		const entry = board.claim("scheduler");
		entry.set("ready");
		entry.release();
		entry.set("error");
		expect(board.snapshot()).toEqual({});
		board.claim("scheduler").set("starting");
		expect(board.snapshot()).toEqual({ scheduler: "starting" });
	});

	it("rejects an unknown state", () => {
		const board = new HealthBoard();
		const entry = board.claim("scheduler");
		expect(() => entry.set("broken" as never)).toThrow("Unknown health state: broken");
	});
});
