import { afterEach, describe, expect, it } from "vitest";
import { areExperimentalFeaturesEnabled } from "../src/core/experimental.ts";

describe("areExperimentalFeaturesEnabled", () => {
	const originalPiExperimental = process.env.VANORA_EXPERIMENTAL;

	afterEach(() => {
		if (originalPiExperimental === undefined) {
			delete process.env.VANORA_EXPERIMENTAL;
		} else {
			process.env.VANORA_EXPERIMENTAL = originalPiExperimental;
		}
	});

	it("returns false when VANORA_EXPERIMENTAL is unset", () => {
		delete process.env.VANORA_EXPERIMENTAL;

		expect(areExperimentalFeaturesEnabled()).toBe(false);
	});

	it("returns false when VANORA_EXPERIMENTAL is empty", () => {
		process.env.VANORA_EXPERIMENTAL = "";

		expect(areExperimentalFeaturesEnabled()).toBe(false);
	});

	it("returns true when VANORA_EXPERIMENTAL is set to 1", () => {
		process.env.VANORA_EXPERIMENTAL = "1";

		expect(areExperimentalFeaturesEnabled()).toBe(true);
	});

	it("returns false when VANORA_EXPERIMENTAL is set to 0", () => {
		process.env.VANORA_EXPERIMENTAL = "0";

		expect(areExperimentalFeaturesEnabled()).toBe(false);
	});

	it("returns false when VANORA_EXPERIMENTAL is set to a non-1 value", () => {
		process.env.VANORA_EXPERIMENTAL = "true";

		expect(areExperimentalFeaturesEnabled()).toBe(false);
	});
});
