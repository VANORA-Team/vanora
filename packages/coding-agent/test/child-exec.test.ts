import { describe, expect, it } from "vitest";
import { deniedReason, parseStatusFiles } from "../src/core/child-exec.ts";

describe("deniedReason", () => {
	it("refuses repository-changing git subcommands", () => {
		expect(deniedReason(["git", "push", "origin", "main"])).toContain("git push");
		expect(deniedReason(["git", "reset", "--hard"])).toContain("git reset");
		expect(deniedReason(["git", "clean", "-fd"])).toContain("git clean");
	});

	it("allows read-only git commands, including fetch", () => {
		expect(deniedReason(["git", "log", "-1"])).toBeUndefined();
		expect(deniedReason(["git", "diff", "--name-only"])).toBeUndefined();
		expect(deniedReason(["git", "fetch", "origin"])).toBeUndefined();
	});

	it("allows other executables and refuses an empty command", () => {
		expect(deniedReason(["node", "-v"])).toBeUndefined();
		expect(deniedReason([])).toBe("An empty command cannot run");
	});
});

describe("parseStatusFiles", () => {
	it("reads paths out of porcelain output", () => {
		expect(parseStatusFiles(" M src/a.ts\0?? src/b.ts\0")).toEqual(["src/a.ts", "src/b.ts"]);
	});
});
