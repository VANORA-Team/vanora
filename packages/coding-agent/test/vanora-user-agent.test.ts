import { describe, expect, it } from "vitest";
import { getVanoraUserAgent } from "../src/utils/vanora-user-agent.ts";

describe("getVanoraUserAgent", () => {
	it("formats the Vanora user agent", () => {
		const runtime = process.versions.bun ? `bun/${process.versions.bun}` : `node/${process.version}`;
		const userAgent = getVanoraUserAgent("1.2.3");

		expect(userAgent).toBe(`vanora/1.2.3 (${process.platform}; ${runtime}; ${process.arch})`);
		expect(userAgent).toMatch(/^vanora\/[^\s()]+ \([^;()]+;\s*[^;()]+;\s*[^()]+\)$/);
	});
});
