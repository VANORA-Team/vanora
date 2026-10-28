import { visibleWidth } from "vanora/tui";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
	VANORA_MARK,
	VANORA_MARK_HEIGHT,
	VANORA_MARK_WIDTH,
	vanoraMarkLines,
	vanoraWordmark,
	vanoraWordmarkTail,
} from "../src/modes/interactive/components/vanora-logo.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

afterEach(() => vi.unstubAllEnvs());

describe("Vanora terminal logo", () => {
	it("draws the header mark as a pointed V", () => {
		initTheme("dark");
		expect(VANORA_MARK_HEIGHT).toBe(3);
		expect(VANORA_MARK_WIDTH).toBe(5);
		expect(VANORA_MARK.map((row) => row.filter(Boolean).length)).toEqual([2, 2, 1]);

		const plain = vanoraMarkLines(false);
		expect(plain).toEqual(["█   █", " █ █", "  █"]);
		expect(plain.join("\n")).not.toContain("\x1b");

		const colored = vanoraMarkLines(true);
		expect(colored.map(visibleWidth)).toEqual(plain.map((line) => line.length));
		expect(colored.join("\n")).toContain("\x1b");
	});

	it("honors NO_COLOR", () => {
		initTheme("dark");
		vi.stubEnv("NO_COLOR", "1");
		expect(vanoraMarkLines()).toEqual(vanoraMarkLines(false));
	});

	it("continues the wordmark after the mark's V", () => {
		expect(vanoraWordmark()).toBe("Vanora");
		expect(vanoraWordmarkTail()).toBe("anora");
	});
});
