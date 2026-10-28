import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
	checkForNewVanoraVersion,
	comparePackageVersions,
	formatVersionCheckError,
	getLatestVanoraRelease,
	getLatestVanoraVersion,
	isNewerPackageVersion,
} from "../src/utils/version-check.ts";
import { allowNetwork } from "./test-network-env.ts";

beforeEach(() => {
	allowNetwork();
	vi.stubEnv("VANORA_UPDATE_URL", "https://updates.example.test/latest");
});

afterEach(() => {
	vi.unstubAllGlobals();
	vi.unstubAllEnvs();
});

describe("Vanora version checks", () => {
	it("compares release versions", () => {
		expect(comparePackageVersions("1.2.4", "1.2.3")).toBeGreaterThan(0);
		expect(comparePackageVersions("1.2.3", "1.2.3")).toBe(0);
		expect(comparePackageVersions("1.2.2", "1.2.3")).toBeLessThan(0);
		expect(comparePackageVersions("5.0.0-beta.20", "5.0.0-beta.9")).toBeGreaterThan(0);
		expect(isNewerPackageVersion("1.2.3", "1.2.3")).toBe(false);
	});

	it("makes no update request without an explicit Vanora source", async () => {
		vi.stubEnv("VANORA_UPDATE_URL", "");
		const fetchMock = vi.fn();
		vi.stubGlobal("fetch", fetchMock);
		await expect(getLatestVanoraRelease("1.2.3")).resolves.toBeUndefined();
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it("uses the configured source and accepts only a newer Vanora release", async () => {
		const fetchMock = vi.fn(async () => Response.json({ packageName: "vanora", version: "1.2.4" }));
		vi.stubGlobal("fetch", fetchMock);
		await expect(checkForNewVanoraVersion("1.2.4")).resolves.toBeUndefined();
		await expect(checkForNewVanoraVersion("1.2.3")).resolves.toEqual({ packageName: "vanora", version: "1.2.4" });
		expect(fetchMock).toHaveBeenCalledWith("https://updates.example.test/latest", expect.any(Object));
	});

	it.each([
		{ packageName: "@earendil-works/pi-coding-agent", version: "9.0.0" },
		{ packageName: "another-package", version: "9.0.0" },
		{ version: "9.0.0" },
		{ packageName: "vanora", version: "latest" },
		{ packageName: "vanora", version: "1.2.4; echo unsafe" },
	])("rejects an unrelated package or invalid version: %j", async (release) => {
		vi.stubGlobal(
			"fetch",
			vi.fn(async () => Response.json(release)),
		);
		await expect(getLatestVanoraRelease("1.2.3")).resolves.toBeUndefined();
	});

	it("retries transient failures only when requested", async () => {
		const fetchMock = vi
			.fn()
			.mockRejectedValueOnce(new Error("fetch failed"))
			.mockResolvedValueOnce(Response.json({ packageName: "vanora", version: "1.2.4" }));
		vi.stubGlobal("fetch", fetchMock);
		await expect(getLatestVanoraVersion("1.2.3", { retry: true })).resolves.toBe("1.2.4");
	});

	it("does not contact the update source in offline mode", async () => {
		vi.stubEnv("VANORA_OFFLINE", "1");
		const fetchMock = vi.fn();
		vi.stubGlobal("fetch", fetchMock);
		await expect(getLatestVanoraRelease("1.2.3")).resolves.toBeUndefined();
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it("can disable automatic checks without disabling explicit checks", async () => {
		vi.stubEnv("VANORA_SKIP_VERSION_CHECK", "1");
		vi.stubGlobal(
			"fetch",
			vi.fn(async () => Response.json({ packageName: "vanora", version: "1.2.4", note: " Read this " })),
		);
		await expect(checkForNewVanoraVersion("1.2.3")).resolves.toBeUndefined();
		await expect(getLatestVanoraRelease("1.2.3")).resolves.toEqual({
			packageName: "vanora",
			version: "1.2.4",
			note: "Read this",
		});
	});

	it("formats nested network errors", () => {
		const error = new Error("fetch failed", {
			cause: new AggregateError([
				Object.assign(new Error("connect timeout"), { code: "ETIMEDOUT" }),
				Object.assign(new Error("network unreachable"), { code: "ENETUNREACH" }),
			]),
		});
		expect(formatVersionCheckError(error)).toBe("fetch failed (ETIMEDOUT, ENETUNREACH)");
	});
});
