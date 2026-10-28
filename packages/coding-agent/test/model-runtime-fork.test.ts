import { getBuiltinModelDataGeneratedAt } from "@earendil-works/pi-ai/providers/all";
import { expect, it } from "vitest";
import { AuthStorage } from "../src/core/auth-storage.ts";
import { ModelRuntime } from "../src/core/model-runtime.ts";
import { InMemoryCodingAgentModelsStore } from "../src/core/models-store.ts";

it("forks cached model catalogs without sharing their mutable provider state", async () => {
	const store = new InMemoryCodingAgentModelsStore();
	const parent = await ModelRuntime.create({
		credentials: AuthStorage.inMemory(),
		modelsPath: null,
		modelsStore: store,
	});
	const base = parent.getModel("anthropic", "claude-sonnet-4-5");
	if (!base) throw new Error("Static Anthropic model missing");
	const cached = { ...base, id: "cached-fork-model", name: "Cached fork model" };
	await store.write("anthropic", {
		models: [cached],
		checkedAt: Date.now(),
		lastModified: Math.max(Date.now(), getBuiltinModelDataGeneratedAt() ?? 0) + 1,
	});
	await parent.refresh({ allowNetwork: false });
	expect(parent.getModel("anthropic", cached.id)).toBeDefined();
	const child = await parent.fork();
	expect(parent.getModel("anthropic", cached.id)).toBeDefined();
	expect(child.getModel("anthropic", cached.id)).toBeDefined();
	await store.delete("anthropic");
	await parent.refresh({ allowNetwork: false });
	expect(parent.getModel("anthropic", cached.id)).toBeUndefined();
	expect(child.getModel("anthropic", cached.id)).toBeDefined();
});
